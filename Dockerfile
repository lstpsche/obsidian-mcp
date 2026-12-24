FROM docker.io/library/rust:1.100.1-trixie@sha256:d8efef4176c256ac3b3a94cb964ce570e37906df5a818b4e8a0993a886b5932f AS chef
WORKDIR /src
RUN cargo install --locked --version 0.1.78 cargo-chef

FROM chef AS planner
COPY Cargo.toml Cargo.lock build.rs ./
COPY src/ src/
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS build
ARG CARGO_FEATURES=embeddings,embeddings-api
COPY --from=planner /src/recipe.json ./
RUN cargo chef cook --locked --release --no-default-features --features "$CARGO_FEATURES" --bins --recipe-path recipe.json

COPY Cargo.toml Cargo.lock build.rs ./
COPY src/ src/
RUN cargo build --locked --release --no-default-features --features "$CARGO_FEATURES" --bins \
    && strip --strip-all target/release/obsidian-mcp target/release/obsidian-semanticd

FROM docker.io/library/debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libstdc++6 openssh-client \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 10001 --user-group obsidian

COPY --from=build /src/target/release/obsidian-mcp /src/target/release/obsidian-semanticd /usr/local/bin/
ENV HOME=/home/obsidian
USER 10001:10001
RUN obsidian-mcp --version && obsidian-semanticd --version

EXPOSE 37842
ENTRYPOINT ["/usr/local/bin/obsidian-mcp"]
CMD ["--help"]
