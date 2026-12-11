FROM rust:1.100-alpine3.24 AS builder

RUN apk add --no-cache musl-dev ca-certificates
WORKDIR /src

# build dependencies in their own layer
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs \
 && cargo build --release --locked \
 && rm -rf src

COPY src src
RUN touch src/main.rs \
 && cargo build --release --locked \
 && mkdir -p /rootfs/tmp /rootfs/etc/ssl/certs \
 && chmod 1777 /rootfs/tmp \
 && cp target/release/action-mailbox-docker-relay /rootfs/ \
 && cp /etc/ssl/certs/ca-certificates.crt /rootfs/etc/ssl/certs/

# static binary, CA bundle for https ingress URLs, /tmp for spooling large messages
FROM scratch

LABEL org.opencontainers.image.authors="Benjamin Bock <bb-docker-images@bock.be>"
LABEL org.opencontainers.image.licenses="MIT"

COPY --from=builder /rootfs /

USER 65532:65532
EXPOSE 2525

CMD ["/action-mailbox-docker-relay"]
