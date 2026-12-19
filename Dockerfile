# syntax=docker/dockerfile:1
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM alpine:3
RUN adduser -D -H -u 10001 bridge
COPY --from=build /src/target/release/dahua-p2p-bridge /usr/local/bin/dahua-p2p-bridge
USER bridge
ENV DH_FORWARD=0.0.0.0:8554:554 RUST_LOG=info
EXPOSE 8554
ENTRYPOINT ["/usr/local/bin/dahua-p2p-bridge"]
