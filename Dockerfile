ARG RUBY_IMAGE=ruby:4.0.10-alpine3.24

FROM ${RUBY_IMAGE} AS builder

WORKDIR "/relay"
COPY Gemfile Gemfile.lock /relay/

ENV BUNDLE_DEPLOYMENT=1
ENV BUNDLE_PATH=/relay/vendor/bundle
# only the installed gems are needed at runtime: drop downloaded .gem archives and docs
RUN bundle install \
 && rm -rf vendor/bundle/ruby/*/cache vendor/bundle/ruby/*/doc vendor/bundle/ruby/*/build_info

COPY lib/* /relay

FROM dhi.io/${RUBY_IMAGE}

ENV GEM_HOME=/relay/vendor/bundle/ruby/4.0.0
ENV GEM_PATH=/relay/vendor/bundle/ruby/4.0.0
# did_you_mean, error_highlight and syntax_suggest are developer aids; skipping them saves startup time and RAM
ENV RUBYOPT="--disable-did_you_mean --disable-error_highlight --disable-syntax_suggest"

LABEL org.opencontainers.image.authors="Benjamin Bock <bb-docker-images@bock.be>"
LABEL org.opencontainers.image.licenses="MIT"

EXPOSE 2525

WORKDIR "/relay"
COPY --from=builder /relay /relay

CMD ["ruby", "-w", "/relay/action_mailbox_relay.rb"]
