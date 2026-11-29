FROM debian:bookworm-slim AS operator-builder

# Matches the checked-in operator Flutter project revision (3.47.5 / Dart 3.13.4).
ARG FLUTTER_VERSION=3.47.5
ARG FLUTTER_REVISION=6a19cca56475dbfba1478ee68d7bd0c2ef891da1
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl git unzip xz-utils \
    && rm -rf /var/lib/apt/lists/* \
    && git init /opt/flutter \
    && git -C /opt/flutter remote add origin https://github.com/flutter/flutter.git \
    && git -C /opt/flutter fetch --depth 1 origin "refs/tags/${FLUTTER_VERSION}:refs/tags/${FLUTTER_VERSION}" \
    && test "$(git -C /opt/flutter rev-parse "refs/tags/${FLUTTER_VERSION}^{commit}")" = "$FLUTTER_REVISION" \
    && git -C /opt/flutter checkout --detach "$FLUTTER_REVISION"
ENV PATH="/opt/flutter/bin:${PATH}"
RUN flutter config --no-analytics && flutter precache --web
WORKDIR /workspace
COPY apps/operator apps/operator
COPY packages/ironloom_client packages/ironloom_client
WORKDIR /workspace/apps/operator
RUN flutter pub get --enforce-lockfile \
    && flutter build web --release --no-web-resources-cdn --no-pub

FROM rust:1.96-alpine3.24 AS builder

WORKDIR /workspace
RUN apk add --no-cache musl-dev
COPY . .
RUN CARGO_BUILD_JOBS=3 cargo build --locked --release -p ironloom-runtime --bin ironloom

FROM alpine:3.24

LABEL org.opencontainers.image.title="Ironloom" \
      org.opencontainers.image.description="Rust software factory service and Flutter operator" \
      org.opencontainers.image.source="https://github.com/VannaDii/ironloom" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.vendor="Veritas Labs"

RUN apk add --no-cache ca-certificates tini bubblewrap git \
    && addgroup -g 1000 -S ironloom \
    && adduser -u 1000 -S -G ironloom -h /var/lib/ironloom ironloom

COPY --from=builder /workspace/target/release/ironloom /usr/local/bin/ironloom
COPY --from=operator-builder /workspace/apps/operator/build/web /usr/share/ironloom/operator
COPY docker/ironloom-runtime/entrypoint.sh /usr/local/bin/ironloom-entrypoint

RUN chmod 0755 /usr/local/bin/ironloom /usr/local/bin/ironloom-entrypoint \
    && mkdir -p /var/lib/ironloom/.ironloom /var/lib/ironloom/projects /var/lib/ironloom/models \
    && chown -R ironloom:ironloom /var/lib/ironloom

ENV IRONLOOM_OPERATOR_ASSETS_ROOT=/usr/share/ironloom/operator
USER ironloom
WORKDIR /var/lib/ironloom
VOLUME ["/var/lib/ironloom/.ironloom", "/var/lib/ironloom/projects", "/var/lib/ironloom/models"]
EXPOSE 8080

ENTRYPOINT ["/sbin/tini", "--", "/usr/local/bin/ironloom-entrypoint"]
