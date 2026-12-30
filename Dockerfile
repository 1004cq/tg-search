FROM rust:1-slim-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock search-settings.json ./
COPY migrations migrations
COPY src src
RUN cargo build --locked --release && cp target/release/tg-search /tg-search

FROM debian:trixie-slim
COPY --from=build /tg-search /usr/local/bin/tg-search
USER 65532:65532
ENTRYPOINT ["tg-search"]
CMD ["run"]
