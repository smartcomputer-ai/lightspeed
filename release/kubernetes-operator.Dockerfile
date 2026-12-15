FROM debian:13-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

ARG LIGHTSPEED_RELEASE_VERSION=0.0.0
ARG LIGHTSPEED_GIT_SHA=unknown
ARG LIGHTSPEED_SOURCE_URL=https://github.com/smartcomputer-ai/lightspeed
LABEL org.opencontainers.image.title="Lightspeed Kubernetes operator" \
      org.opencontainers.image.version=$LIGHTSPEED_RELEASE_VERSION \
      org.opencontainers.image.revision=$LIGHTSPEED_GIT_SHA \
      org.opencontainers.image.source=$LIGHTSPEED_SOURCE_URL

RUN apt-get update \
    && apt-get install --yes --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY dist/bin/lightspeed-provider-kubernetes /usr/local/bin/lightspeed-provider-kubernetes
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/lightspeed-provider-kubernetes"]
