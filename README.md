This provides an SMTP Service which posts any e-mail it receives to an HTTP endpoint. It works with Ruby on Rails' [Action Mailbox](https://guides.rubyonrails.org/action_mailbox_basics.html) and with [Laravel Mailbox](https://github.com/beyondcode/laravel-mailbox).

It can be used e.g. as a Transport behind a Relay Domain behind a real mail server like Mailcow. No guarantees are made when used directly on the public internet.
There's no filtering nor authentication... but PRs are welcome.

Source: https://github.com/bb/action-mailbox-docker-relay

It is written in Rust (tokio + reqwest) and ships as a ~2.6 MB `scratch` image that idles at ~2 MiB RAM.
The SMTP dialog is a faithful port of [midi-smtp-server](https://github.com/4commerce-technologies-AG/midi-smtp-server), which the earlier Ruby version used,
and the HTTP request matches [ActionMailbox::Relayer](https://github.com/rails/rails/blob/main/actionmailbox/lib/action_mailbox/relayer.rb).
Messages are streamed: memory stays flat even for 100 MiB mails.

Docker Hub: https://hub.docker.com/r/bock/action-mailbox-docker-relay

The Ruby version (1.x) is still available: pin `bock/action-mailbox-docker-relay:1` to keep it. Its source is at the tag [v1.0.0](https://github.com/bb/action-mailbox-docker-relay/tree/v1.0.0).

## Environment

* `INGRESS_PASSWORD` (required): the password which should be used to authenticate to the Rails application. 
* `URL` (required): the URL which the e-mails should be posted to, e.g. `https://example.org/rails/action_mailbox/relay/inbound_emails`.
* `INGRESS_USERNAME` (optional, default: `actionmailbox`): the username for HTTP Basic auth. Use `laravel-mailbox` for Laravel Mailbox.
* `CONTENT_TYPE` (optional, default: `message/rfc2822` if `INGRESS_USERNAME` is `laravel-mailbox`, else `message/rfc822`): the `Content-Type` of the POST.
* `HOSTS` (optional, default: `0.0.0.0`): the host or hosts (comma separated) which the server should bind to.
* `PORTS` (optional, default: `2525`): the port or ports (comma separated) which the server should listen on.
* `LOG_LEVEL` (optional, default: `WARN`, fallback to `DEBUG` if unknown, case-insensitive): one of `DEBUG`, `INFO`, `WARN`, `ERROR`, `FATAL`, `ANY`
  * ERROR: only failures printed to stdout
  * WARN: messages on startup, shutdown, transient errors
  * INFO: one line per mail processed
  * DEBUG: everything
* `MAX_MESSAGE_SIZE` (optional, default: `104857600` = 100 MiB): largest accepted message in bytes. Larger messages are rejected after the end of `DATA` with `552 Requested mail action aborted: exceeded storage allocation`; the bytes beyond the limit are discarded, not buffered.
* `MAX_PROCESSINGS` (optional, default: `16`): number of SMTP sessions handled simultaneously. Further connections are accepted but wait for a free slot before they get the greeting.
* `MAX_CONNECTIONS` (optional, default: `100`, or `MAX_PROCESSINGS` if that is higher): number of open TCP connections (waiting ones included). Beyond that, connections are answered with `421` and closed.
* `TMPDIR` (optional, default: `/tmp`): messages larger than 1 MiB are spooled to an anonymous temporary file in this directory instead of being kept in memory.

Invalid values for the `MAX_*` variables abort the start with exit code 113, a `URL` without `http://` or `https://` and a host with exit code 1, and so does a `CONTENT_TYPE` with characters other than visible ASCII.

On startup, the relay logs a warning for a combination the ingress would reject. Each one would otherwise show up only as `451` for every mail:

| `INGRESS_USERNAME` | `CONTENT_TYPE` | `URL` path | Warning |
|---|---|---|---|
| `actionmailbox` | `message/rfc822` | ends in `/rails/action_mailbox/relay/inbound_emails` | none |
| `actionmailbox` | anything else | | Rails answers `415` |
| `actionmailbox` | | ends in anything else | Rails answers `404` |
| `laravel-mailbox` | `message/rfc2822` | ends in `/mailcare` | none |
| `laravel-mailbox` | anything else | | Laravel answers `302` |
| `laravel-mailbox` | | ends in anything else | Laravel answers `404` |
| any other | `message/rfc822` or `message/rfc2822` | any | none |
| any other | anything else | any | unknown `CONTENT_TYPE` |

Fixed limits: at most 1000 recipients per message (`452`) and 1024 bytes per address (`501`).

A message is only accepted (`250`) once the ingress has answered with a 2xx status. If the ingress is unreachable, times out, rejects the credentials or answers with any other status, the relay replies `451 Requested action aborted: local error in processing`, so the sending mail server keeps the message and retries later. The cause is logged as `TRANSIENT FAILURE`.

`DATA` ends only on `.` CRLF after a CRLF-terminated line; any other lone `.` (e.g. after a bare LF) is kept as message content, which prevents SMTP smuggling.


## Example Docker Compose file

### Essentials

Be sure to change the ingress password!

```yaml
services:
  example-mailbox:
    image: bock/action-mailbox-docker-relay
    environment:
      URL: https://example.org/rails/action_mailbox/relay/inbound_emails
      INGRESS_PASSWORD: secr3t
```

### Using mailcow network

Add it to mailcow under *Admin* -> *Routing* -> *Transport Maps*.
Destination: e.g. `example.org`
Next hop: e.g. `example-mailbox:2525`
Username/Password not needed.

```yaml
services:
  example-mailbox:
    image: bock/action-mailbox-docker-relay
    environment:
      URL: https://example.org/rails/action_mailbox/relay/inbound_emails
      INGRESS_PASSWORD: secr3t
    networks:
      - mailcowdockerized_mailcow-network

networks:
  mailcowdockerized_mailcow-network:
    external: true
```

### Using a template for multiple containers

```yaml
x-base: &base
  image: bock/action-mailbox-docker-relay
  networks:
    - mailcowdockerized_mailcow-network

services:
  example-mailbox:
    <<: *base
    environment:
      URL: https://example.org/rails/action_mailbox/relay/inbound_emails
      INGRESS_PASSWORD: secr3t

  examplecom-mailbox:
    <<: *base
    environment:
      URL: https://www.example.com/rails/action_mailbox/relay/inbound_emails
      INGRESS_PASSWORD: secr3t

networks:
  mailcowdockerized_mailcow-network:
    external: true
```


### Laravel Mailbox

Set `MAILBOX_DRIVER=mailcare` and `MAILBOX_HTTP_PASSWORD` in the Laravel app. The `mailcare` driver takes the raw message, as Action Mailbox does.
Laravel Mailbox ignores messages without a `From` header, and still answers `200`.
If you changed `MAILBOX_HTTP_USERNAME`, set the same `INGRESS_USERNAME` and also `CONTENT_TYPE: message/rfc2822`: that default only applies to the username `laravel-mailbox`.

```yaml
services:
  example-mailbox:
    image: bock/action-mailbox-docker-relay
    environment:
      URL: https://example.org/laravel-mailbox/mailcare
      INGRESS_USERNAME: laravel-mailbox
      INGRESS_PASSWORD: secr3t
```

### Keeping large messages off the disk

Messages over 1 MiB are spooled to `/tmp`. To keep them in memory instead, mount `/tmp` as tmpfs and size it for `MAX_PROCESSINGS` times the largest message you expect. If it fills up, the relay answers `451` and the sender retries later.

```yaml
services:
  example-mailbox:
    image: bock/action-mailbox-docker-relay
    environment:
      URL: https://example.org/rails/action_mailbox/relay/inbound_emails
      INGRESS_PASSWORD: secr3t
    tmpfs:
      - /tmp:size=2g
```

### Public (use at your own risk)

```yaml
services:
  example-mailbox:
    image: bock/action-mailbox-docker-relay
    environment:
      URL: https://example.org/rails/action_mailbox/relay/inbound_emails
      INGRESS_PASSWORD: secr3t
    ports:
      - "25:2525"
```

## Alternative approaches

You *do not* need this, if you use an external email provider which provides webhooks like those described in the [Action Mailer Basics Rails Guide](https://guides.rubyonrails.org/action_mailbox_basics.html) (Mailgun, Mandrill, Postmark, Sendgrid).

You *do not* need this, if you run and configure your own mail server like those described in the [Action Mailer Basics Rails Guide](https://guides.rubyonrails.org/action_mailbox_basics.html) (Exim, Postfix, Qmail).

You do not need this, if you use Amazon SES/SNS. In this case you can use other 3rd party integrations like [action_mailbox_amazon_ingress](https://github.com/bobf/action_mailbox_amazon_ingress).

[Action-mailbox-docker-postfix-relay](https://github.com/Loumaris/action-mailbox-docker-postfix-relay) by Loumaris / Christian Heimke provides roughly the same features, however you *must* build the Docker images yourself as the configuration will be hardcoded. It runs a full Postfix server and contains a minimal Rails app while this project only runs a single static binary which receives the Mail and triggers the webhook. Their Docker image size on disk is ~675 MB while this is ~2.6 MB.

[PostalServer allows receiving e-mail by HTTP](https://docs.postalserver.io/developer/http-payloads), however you'll need a custom Action Mailbox ingress to process their raw message payload.

[mail_room](https://github.com/tpitale/mail_room) gem allows polling IMAP mailboxes, so you could use it with GMail. It also works with Outlook / Hotmail.


## Development

```sh
cargo test
cargo build --release
docker build -t action-mailbox-docker-relay .
integration/run.sh action-mailbox-docker-relay
```

The integration test runs the image against a fake ingress and compares the SMTP dialog and every relayed message with `integration/expected.txt`. It is shared with the Ruby version, and CI runs it for every pull request and before every push to Docker Hub.
