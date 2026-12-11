ARG RUBY_IMAGE=ruby:4.0.10-alpine3.24

FROM ${RUBY_IMAGE} AS builder

WORKDIR "/relay"
COPY Gemfile Gemfile.lock /relay/

ENV BUNDLE_DEPLOYMENT=1
ENV BUNDLE_PATH=/relay/vendor/bundle
# --standalone writes vendor/bundle/bundler/setup.rb, which puts the gems on the load path
# without Bundler or GEM_HOME (whose path would contain the Ruby ABI version).
# Only the installed gems are needed at runtime: drop downloaded .gem archives and docs.
RUN bundle install --standalone \
 && rm -rf vendor/bundle/ruby/*/cache vendor/bundle/ruby/*/doc vendor/bundle/ruby/*/build_info

COPY lib/* /relay

FROM dhi.io/${RUBY_IMAGE}

# did_you_mean, error_highlight and syntax_suggest are developer aids; skipping them saves startup time and RAM
ENV RUBYOPT="--disable-did_you_mean --disable-error_highlight --disable-syntax_suggest"

LABEL org.opencontainers.image.authors="Benjamin Bock <bb-docker-images@bock.be>"
LABEL org.opencontainers.image.licenses="MIT"

EXPOSE 2525

WORKDIR "/relay"
COPY --from=builder /relay /relay

CMD ["ruby", "-w", "-r/relay/vendor/bundle/bundler/setup", "/relay/action_mailbox_relay.rb"]
