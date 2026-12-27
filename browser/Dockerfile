FROM rust:1.93-bookworm AS build
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY static ./static
RUN cargo build --locked --release

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && apt-get clean && useradd --system --uid 10001 browser
COPY --from=build /app/target/release/solidbackup-browser /usr/local/bin/solidbackup-browser
USER 10001
ENV BROWSER_LISTEN=0.0.0.0:8080
EXPOSE 8080
ENTRYPOINT ["solidbackup-browser"]
