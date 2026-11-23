# Build
FROM rust:1-bookworm AS build
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && cargo build --release && rm -rf src
COPY migrations migrations
COPY src src
RUN touch src/main.rs && cargo build --release

# Run
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 agent
COPY --from=build /app/target/release/agent-server /usr/local/bin/agent-server
USER agent
EXPOSE 8080
CMD ["agent-server"]
