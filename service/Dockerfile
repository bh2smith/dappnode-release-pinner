# The pinning service as a static musl binary in a small Alpine image.
# The Dappnode package in ../package builds it; `docker build service` works too.

FROM rust:1.100-alpine3.25 AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN cargo build --release --locked \
 && strip target/release/release-pinner-service

FROM alpine:3.25
# CA certificates for GitHub; the shell runs the entrypoint.
RUN apk add --no-cache ca-certificates \
 && adduser -D -H -u 10001 pinner \
 && mkdir -p /etc/release-pinner /var/lib/release-pinner \
 && chown pinner:pinner /var/lib/release-pinner
COPY --from=build /src/target/release/release-pinner-service /usr/local/bin/
COPY entrypoint.sh /usr/local/bin/release-pinner-entrypoint
# The configuration stays root-owned, so the service cannot change its own rules.
USER pinner
EXPOSE 8080
ENTRYPOINT ["release-pinner-entrypoint"]
