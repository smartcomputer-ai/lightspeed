FROM node:24.21.0-bookworm-slim@sha256:0e0ff40c39bc087845bfb27465a0df4ea419520094bc35842ff83dd8cbe6f9b6

ENV NODE_ENV=production
ARG LIGHTSPEED_RELEASE_VERSION=0.0.0
ARG LIGHTSPEED_GIT_SHA=unknown
# The repository that built the image; release builds come from the public one.
ARG LIGHTSPEED_SOURCE_URL=https://github.com/smartcomputer-ai/lightspeed
ENV LIGHTSPEED_RELEASE_VERSION=$LIGHTSPEED_RELEASE_VERSION
LABEL org.opencontainers.image.title="Lightspeed Configurator MCP" \
      org.opencontainers.image.version=$LIGHTSPEED_RELEASE_VERSION \
      org.opencontainers.image.revision=$LIGHTSPEED_GIT_SHA \
      org.opencontainers.image.source=$LIGHTSPEED_SOURCE_URL
WORKDIR /app
COPY dist/configurator-mcp/ /app/
# Numeric IDs let Kubernetes verify runAsNonRoot from image metadata.
USER 1000:1000
EXPOSE 18081
CMD ["node", "dist/bin.js"]
