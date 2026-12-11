FROM rust:1-slim AS build
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=build /app/target/release/botnex-filestore-bot ./botnex-filestore-bot
VOLUME ["/app/data"]
ENV DATABASE_PATH=/app/data/filestore.db
CMD ["./botnex-filestore-bot"]
