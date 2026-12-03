# Installation

## From crates.io

```sh
cargo install obsidian-mcp
```

The default build has no embedding backend. Semantic search needs one or both of these features:

| Feature | Backend | Binary impact |
|---------|---------|---------------|
| `embeddings` | Local model through ONNX Runtime (fastembed) | Adds about 60 MB |
| `embeddings-api` | Any OpenAI-compatible `/v1/embeddings` server: OpenAI, Ollama, vLLM, LM Studio, OpenRouter | No model weights; includes tokenizer support |

```sh
cargo install obsidian-mcp --features embeddings
cargo install obsidian-mcp --features embeddings-api
cargo install obsidian-mcp --features embeddings,embeddings-api
```

When both are compiled in, `OBSIDIAN_EMBEDDING_PROVIDER` selects which one runs. See [Semantic search](semantic-search.md) for configuration.

`cargo install` also installs `obsidian-semanticd`, the shared semantic daemon, with the same feature set.

### Platform notes

- **Windows:** local `embeddings` builds require a recent MSVC Build Tools toolset for ONNX Runtime. MSVC 14.44+ is known to work; older VS 2019-era 14.2x toolsets may fail to link with `__std_find_trivial_8`. Use `--features embeddings-api` to use an external embedding server without bundling ONNX Runtime.
- **Intel macOS:** the ONNX dependency has no prebuilt Intel macOS library. Install with `--features embeddings-api` instead of `--features embeddings`.

## Pre-built binaries

Download from [GitHub Releases](https://github.com/lstpsche/obsidian-mcp/releases/latest):

| Platform | Archive |
|----------|---------|
| Linux x86_64 | `obsidian-mcp-<version>-x86_64-unknown-linux-gnu.tar.gz` |
| Linux ARM64 | `obsidian-mcp-<version>-aarch64-unknown-linux-gnu.tar.gz` |
| macOS Intel | `obsidian-mcp-<version>-x86_64-apple-darwin.tar.gz` |
| macOS Apple Silicon | `obsidian-mcp-<version>-aarch64-apple-darwin.tar.gz` |
| Windows x86_64 | `obsidian-mcp-<version>-x86_64-pc-windows-msvc.zip` |

Release binaries for Linux, Windows and Apple Silicon macOS include both the local and API embedding backends. Intel macOS binaries include the API backend only. Every release archive is smoke-tested on its native target. The ARM64 Linux archives use the Ubuntu 24.04 release runner's glibc and C++ runtime, and Debian 12's system libraries lack symbols required by their bundled ONNX Runtime. To use a remote embedding provider on Debian 12, build locally with `--no-default-features --features embeddings-api`.

Semantic daemon archives are published per target as `obsidian-semanticd-<version>-<target>.tar.gz` (Unix) or `.zip` (Windows), together with `checksums.sha256`.

`obsidian-mcp upgrade` does not update release-archive installations. Replace the binaries manually.

## Container image

The [`.github/workflows/container.yml`](../.github/workflows/container.yml) workflow publishes two Linux x86_64 images under the repository owner's GitHub Container Registry namespace.
Both include `obsidian-semanticd` and support local and SFTP vaults.

| Image | Embedding backends |
|-------|--------------------|
| `obsidian-mcp` | Local ONNX Runtime and external embeddings API |
| `obsidian-mcp-lite` | External embeddings API only |

Use the Git release tag for a release image or the `sha-<commit>` tag for a specific revision.
To enable semantic search with the lite image, configure your existing OpenAI-compatible endpoint as described in [Semantic search](semantic-search.md#api-endpoint).

```sh
IMAGE=ghcr.io/lstpsche/obsidian-mcp:vX.Y.Z
docker run --rm -i --mount "type=bind,source=/path/to/vault,target=/vault" "$IMAGE" /vault
```

The image runs as UID and GID 10001 by default.
Give that user the required vault permissions, or use `--user "$(id -u):$(id -g)" --env HOME=/tmp` to run with your host user's IDs.

For HTTP over IPv4, publish the port on the host's IPv4 loopback address.

```sh
docker run --rm -p 127.0.0.1:37842:37842 \
  --mount "type=bind,source=/path/to/vault,target=/vault" \
  "$IMAGE" --http --host 0.0.0.0 /vault
```

Connect to `http://127.0.0.1:37842/mcp`.

For HTTP over IPv6, use an IPv6-enabled Docker network and publish the port on the host's IPv6 loopback address.

```sh
docker network create --ipv6 obsidian-ipv6
docker run --rm --network obsidian-ipv6 -p '[::1]:37842:37842' \
  --mount "type=bind,source=/path/to/vault,target=/vault" \
  "$IMAGE" --http --host :: /vault
```

Connect to `http://[::1]:37842/mcp`.

## From source

With the repository cloned, install the latest `main`:

```sh
./bin/install-edge
```

This pulls `main` and runs `cargo install --path . --features embeddings`.

## Next steps

- [Connect a client](clients.md)
- [Enable semantic search](semantic-search.md)
- [Upgrade an installation](upgrading.md)
