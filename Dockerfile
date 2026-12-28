# Render deployment for tinyxyz-run (0xdopewilly 2m strategy)
# Build stage
FROM rust:1.100.1 AS builder
WORKDIR /app
COPY . .
RUN cargo build --release -p tinyxyz-run

# Runtime stage
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
RUN mkdir -p /app/logs
COPY --from=builder /app/target/release/tinyxyz-run /usr/local/bin/tinyxyz-run
COPY tiny.toml /app/tiny.toml

# The bot binds $PORT (Render injects it) to answer keep-alive health checks.
# Switch `live` -> `paper` in Render's start command to dry-run first.
CMD ["tinyxyz-run", "live", "--config", "/app/tiny.toml"]
