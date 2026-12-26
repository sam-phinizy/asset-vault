FROM rust:1-bookworm AS builder
WORKDIR /app
COPY Cargo.toml ./
RUN mkdir -p src && echo 'fn main() {}' > src/main.rs && cargo build --release && rm -rf src
COPY src ./src
COPY static ./static
RUN touch src/main.rs && cargo build --release

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/asset-vault /usr/local/bin/asset-vault
ENV PORT=3000 LIBRARY_DIR=/data/assets DB_PATH=/app/data/vault.db
EXPOSE 3000
CMD ["asset-vault"]
