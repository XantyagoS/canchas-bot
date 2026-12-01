# --- Build stage ---
FROM rust:1.100-slim-bookworm AS build
WORKDIR /app

# Cache dependencies: build them with a dummy main first, so code changes don't rebuild them.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo "fn main() {}" > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src target/release/deps/canchas_bot* target/release/canchas-bot* \
       target/release/.fingerprint/canchas-bot-*

# Migrations are embedded into the binary at compile time (sqlx::migrate!).
COPY migrations ./migrations
COPY src ./src
# touch: COPY keeps old mtimes, which can make cargo think the dummy build is still fresh.
RUN touch src/main.rs && cargo build --release --locked

# --- Runtime stage ---
FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 app
COPY --from=build /app/target/release/canchas-bot /usr/local/bin/canchas-bot
USER app
ENV RUST_LOG=info
CMD ["canchas-bot"]
