//! Environment configuration, identical to the Ruby version (names, defaults, exit codes).

use std::process::exit;

pub const DEFAULT_MAX_MESSAGE_SIZE: u64 = 100 * 1024 * 1024;
pub const DEFAULT_MAX_PROCESSINGS: usize = 16;
pub const DEFAULT_MAX_CONNECTIONS: usize = 100;
/// username, content type and URL path suffix each known ingress expects
const KNOWN_INGRESSES: [(&str, &str, &str); 2] = [
    (
        "actionmailbox",
        "message/rfc822",
        "/rails/action_mailbox/relay/inbound_emails",
    ),
    ("laravel-mailbox", "message/rfc2822", "/mailcare"),
];

pub struct Config {
    pub url: String,
    pub username: String,
    pub password: String,
    pub content_type: String,
    pub hosts: Vec<String>,
    pub ports: Vec<String>,
    pub log_threshold: u8,
    pub max_message_size: u64,
    pub max_processings: usize,
    pub max_connections: usize,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn optional(name: &str) -> Option<String> {
    env(name).filter(|v| !v.is_empty())
}

fn required(name: &str, code: i32) -> String {
    optional(name).unwrap_or_else(|| {
        println!("{name} is required");
        exit(code)
    })
}

fn positive_integer<T: std::str::FromStr + PartialOrd + Default>(name: &str) -> Option<T> {
    let value = env(name).unwrap_or_default();
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    match value.parse::<T>() {
        Ok(n) if n > T::default() => Some(n),
        _ => {
            println!("{name} must be a positive integer");
            exit(113)
        }
    }
}

fn fail(msg: &str) -> ! {
    eprintln!("{msg}");
    exit(1)
}

/// Splits like midi-smtp-server: spaces removed, comma separated, no empty items.
fn list(value: &str) -> Vec<String> {
    let cleaned: String = value.chars().filter(|c| *c != ' ').collect();
    if cleaned.is_empty() {
        return Vec::new();
    }
    cleaned.split(',').map(str::to_owned).collect()
}

pub fn from_env() -> Config {
    let url = required("URL", 111);
    let password = required("INGRESS_PASSWORD", 112);
    let username = optional("INGRESS_USERNAME").unwrap_or_else(|| "actionmailbox".into());
    let content_type = optional("CONTENT_TYPE").unwrap_or_else(|| {
        let known = KNOWN_INGRESSES.iter().find(|(user, ..)| *user == username);
        known
            .map_or("message/rfc822", |(_, content_type, _)| content_type)
            .into()
    });

    let hosts = list(&env("HOSTS").unwrap_or_else(|| "0.0.0.0".into()));
    let ports = list(&env("PORTS").unwrap_or_else(|| "2525".into()));
    if ports.is_empty() {
        fail("Missing port(s) to bind service(s) to!");
    }
    if ports.iter().any(String::is_empty) {
        fail(r#"Do not use empty value "" for port(s). Please use specific port(s)!"#);
    }
    if hosts.is_empty() {
        fail(
            r#"No hosts defined! Please use specific hostnames and / or ip_addresses or "*" for wildcard!"#,
        );
    }
    if hosts.iter().any(String::is_empty) {
        fail(
            r#"Detected an empty identifier in given hosts! Please use specific hostnames and / or ip_addresses or "*" for wildcard!"#,
        );
    }

    // WARN if not present, DEBUG if wrong/unknown
    let level = env("LOG_LEVEL")
        .unwrap_or_else(|| "WARN".into())
        .to_uppercase();
    let log_threshold = crate::log::LABELS
        .iter()
        .position(|l| *l == level)
        .unwrap_or(0) as u8;

    let max_message_size = positive_integer("MAX_MESSAGE_SIZE").unwrap_or(DEFAULT_MAX_MESSAGE_SIZE);
    let max_processings = positive_integer("MAX_PROCESSINGS").unwrap_or(DEFAULT_MAX_PROCESSINGS);
    // waiting connections each hold a task: cap them so a flood gets 421 instead
    let max_connections = positive_integer("MAX_CONNECTIONS")
        .unwrap_or_else(|| DEFAULT_MAX_CONNECTIONS.max(max_processings));
    let max_processings = max_processings.min(max_connections);

    Config {
        url,
        username,
        password,
        content_type,
        hosts,
        ports,
        log_threshold,
        max_message_size,
        max_processings,
        max_connections,
    }
}

/// Startup warnings for settings a known ingress would reject (with 415, 302 or 404).
pub fn warnings(username: &str, content_type: &str, path: &str) -> Vec<String> {
    let mut warnings = Vec::new();
    match KNOWN_INGRESSES.iter().find(|(user, ..)| *user == username) {
        Some((_, expected_type, expected_path)) => {
            if content_type != *expected_type {
                warnings.push(format!(
                    "INGRESS_USERNAME {username} expects CONTENT_TYPE {expected_type}, not {content_type}"
                ));
            }
            if !path.ends_with(expected_path) {
                warnings.push(format!(
                    "INGRESS_USERNAME {username} expects a URL ending in {expected_path}, not {path}"
                ));
            }
        }
        None if !KNOWN_INGRESSES
            .iter()
            .any(|(_, known, _)| *known == content_type) =>
        {
            warnings.push(format!(
                "Unknown CONTENT_TYPE {content_type}: Rails expects message/rfc822, Laravel Mailbox message/rfc2822"
            ));
        }
        None => {}
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::warnings;

    const RAILS: &str = "/rails/action_mailbox/relay/inbound_emails";

    #[test]
    fn known_combinations_do_not_warn() {
        assert!(warnings("actionmailbox", "message/rfc822", RAILS).is_empty());
        assert!(warnings("actionmailbox", "message/rfc822", &format!("/app{RAILS}")).is_empty());
        assert!(
            warnings(
                "laravel-mailbox",
                "message/rfc2822",
                "/laravel-mailbox/mailcare"
            )
            .is_empty()
        );
        assert!(warnings("someone", "message/rfc2822", "/anything").is_empty());
    }

    #[test]
    fn mismatches_warn() {
        assert_eq!(warnings("actionmailbox", "message/rfc2822", RAILS).len(), 1);
        assert_eq!(warnings("actionmailbox", "message/rfc822", "/x").len(), 1);
        assert_eq!(
            warnings("laravel-mailbox", "message/rfc822", RAILS).len(),
            2
        );
        assert_eq!(warnings("someone", "message/global", "/x").len(), 1);
    }
}
