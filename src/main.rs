//! SMTP server which posts every received e-mail to a Rails Action Mailbox relay ingress.

mod config;
#[macro_use]
mod log;
mod relay;
mod smtp;
mod spool;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use socket2::{Domain, Socket, Type};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Notify, Semaphore, watch};

use crate::config::Config;
use crate::log::{DEBUG, ERROR, INFO, WARN};

pub struct Shared {
    pub config: Config,
    pub hostname: String,
    pub relayer: relay::Relayer,
    pub processings: Semaphore,
    pub connections: AtomicUsize,
    /// notified when the last connection closes
    pub idle: Notify,
    pub shutdown: watch::Sender<bool>,
}

/// Completes once shutdown was requested. (Wrapping `wait_for` keeps its
/// non-Send guard out of the callers' futures.)
pub async fn stopped(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|stop| *stop).await;
}

fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: buf is valid for buf.len() bytes; gethostname NUL-terminates on success
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return "localhost".into();
    }
    let len = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

fn fatal(msg: impl std::fmt::Display) -> ! {
    log!(ERROR, "{msg}");
    eprintln!("{msg}");
    std::process::exit(1)
}

/// Resolves HOSTS/PORTS the way midi-smtp-server does: host n uses port entry n
/// (or the last one), a port entry may list several ports separated by ':'.
/// "*" binds the wildcard address (dual-stack if IPv6 is available).
async fn addresses(config: &Config) -> Vec<(SocketAddr, bool)> {
    let mut result = Vec::new();
    for (index, host) in config.hosts.iter().enumerate() {
        let ports = config
            .ports
            .get(index)
            .unwrap_or_else(|| config.ports.last().expect("validated"));
        let ips: Vec<(IpAddr, bool)> = if host == "*" {
            vec![(IpAddr::V6(Ipv6Addr::UNSPECIFIED), true)]
        } else if let Ok(ip) = host.parse::<IpAddr>() {
            vec![(ip, false)]
        } else {
            let mut ips: Vec<(IpAddr, bool)> = Vec::new();
            match tokio::net::lookup_host((host.as_str(), 0)).await {
                Ok(found) => found.for_each(|a| {
                    if !ips.iter().any(|(ip, _)| *ip == a.ip()) {
                        ips.push((a.ip(), false))
                    }
                }),
                Err(e) => fatal(format!("Unable to resolve host {host}: {e}")),
            }
            ips
        };
        for port in ports.split(':') {
            let port: u16 = port
                .parse()
                .unwrap_or_else(|_| fatal(format!("Invalid port {port:?}")));
            for (ip, wildcard) in &ips {
                result.push((SocketAddr::new(*ip, port), *wildcard));
            }
        }
    }
    result
}

fn listen(addr: SocketAddr, wildcard: bool) -> std::io::Result<TcpListener> {
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, None)?;
    socket.set_reuse_address(true)?;
    if wildcard {
        socket.set_only_v6(false)?;
    }
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    TcpListener::from_std(socket.into())
}

async fn accept_loop(shared: Arc<Shared>, listener: TcpListener) {
    let mut shutdown = shared.shutdown.subscribe();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, peer)) => {
                    let _ = stream.set_nodelay(true);
                    let local = stream.local_addr().unwrap_or(peer);
                    tokio::spawn(smtp::serve(shared.clone(), stream, peer, local));
                }
                Err(e) => {
                    // e.g. EMFILE: back off instead of spinning
                    log!(ERROR, "accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
            _ = stopped(&mut shutdown) => return,
        }
    }
}

async fn run(config: Config) {
    let relayer = relay::Relayer::new(
        &config.url,
        &config.username,
        &config.password,
        &config.content_type,
    )
    .unwrap_or_else(|e| fatal(e));
    for warning in config::warnings(&config.username, &config.content_type, relayer.url.path()) {
        log!(WARN, "{warning}");
    }
    log!(
        WARN,
        "Starting ActionMailboxDockerRelayServer [Rust v{}] relaying to {}",
        env!("CARGO_PKG_VERSION"),
        config.url
    );

    let mut listeners = Vec::new();
    for (addr, wildcard) in addresses(&config).await {
        log!(
            INFO,
            "Starting service on {}:{}",
            if wildcard {
                "*".into()
            } else {
                addr.ip().to_string()
            },
            addr.port()
        );
        let listener = listen(addr, wildcard).or_else(|e| {
            if wildcard {
                // no IPv6 in this container: fall back to IPv4 only
                log!(DEBUG, "IPv6 wildcard unavailable ({e}), using 0.0.0.0");
                listen(
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), addr.port()),
                    false,
                )
            } else {
                Err(e)
            }
        });
        listeners
            .push(listener.unwrap_or_else(|e| fatal(format!("Unable to listen on {addr}: {e}"))));
    }

    let shared = Arc::new(Shared {
        processings: Semaphore::new(config.max_processings),
        config,
        hostname: hostname(),
        relayer,
        connections: AtomicUsize::new(0),
        idle: Notify::new(),
        shutdown: watch::channel(false).0,
    });
    for listener in listeners {
        tokio::spawn(accept_loop(shared.clone(), listener));
    }

    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    let mut int = signal(SignalKind::interrupt()).expect("SIGINT handler");
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {
            println!();
            log!(WARN, "Ctrl-C interrupted, exit now...");
        }
    }

    log!(INFO, "Shutdown ActionMailboxDockerRelayServer...");
    shared.shutdown.send_replace(true);
    // idle sessions answer 221 right away; give running deliveries up to 2s, like midi-smtp-server
    let drained = async {
        loop {
            let idle = shared.idle.notified();
            if shared
                .connections
                .load(std::sync::atomic::Ordering::Relaxed)
                == 0
            {
                return;
            }
            idle.await;
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), drained).await;
    log!(WARN, "ActionMailboxDockerRelayServer down!");
}

fn main() {
    let config = config::from_env();
    log::set_threshold(config.log_threshold);
    // ring keeps the binary small and builds without cmake; the TLS hop to the
    // ingress does not need aws-lc-rs' post-quantum key exchange
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(run(config));
}
