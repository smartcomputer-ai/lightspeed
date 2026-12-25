FROM node:24.21.0-bookworm-slim@sha256:0e0ff40c39bc087845bfb27465a0df4ea419520094bc35842ff83dd8cbe6f9b6 AS node
FROM rust:1.100.1-bookworm@sha256:ee8a3230f0354f37138a93947f3e75893448215e160623e125340aa2da114b1d

COPY --from=node /usr/local/ /usr/local/
RUN apt-get update \
    && apt-get install --yes --no-install-recommends \
        binutils ca-certificates clang cmake git libprotobuf-dev libssl-dev musl-tools pkg-config protobuf-compiler \
    && test -f /usr/include/google/protobuf/duration.proto \
    && rm -rf /var/lib/apt/lists/*
# The environment daemon ships as a static musl binary so it runs on any
# Linux image, whatever glibc it carries; musl-tools provides the C
# toolchain aws-lc-rs compiles with for that target.
RUN rustup target add x86_64-unknown-linux-musl
RUN git config --system --add safe.directory /workspace

ENV PROTOC_INCLUDE=/usr/include

WORKDIR /workspace
