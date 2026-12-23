FROM rust:1.100.1-trixie AS build
WORKDIR /src
COPY . .
RUN cargo build --locked --release -p cupel-acp

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* && mkdir -p /repo /state/sessions
COPY --from=build /src/target/release/cupel-acp /usr/local/bin/cupel-acp
ENTRYPOINT ["/usr/local/bin/cupel-acp"]
