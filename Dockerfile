FROM docker.io/library/rust:1.100.1-trixie@sha256:a3bc561ec852be20425a44271bb91b77669b42e6a46e6798b3e1d4d7f4666674 AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock build.rs ./
COPY src/ src/
RUN cargo build --locked --release --features embeddings,embeddings-api --bins

FROM docker.io/library/debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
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
