# OPAAL

[OPAAL](https://opaal-lang.org) (Operational Programming & Automation Language)
is a typed language for automating tasks. You can transform structured data in
pipelines, reuse functions across scripts, and explicitly control which external
tools a task can run.

The interpreter is written in Rust. It parses source code into an abstract
syntax tree (AST) and evaluates the tree directly.

## Installation

Each package includes the `opaal` CLI and `opaal-language-server`.
[Binary downloads](https://opaal-lang.org/download/) are also available.

### DNF (Fedora)

```sh
sudo dnf copr enable ajhahnde/opaal
sudo dnf install opaal
```

### Homebrew (macOS and Linux)

```sh
brew install ajhahnde/opaal/opaal
```

### APT (Debian and Ubuntu)

Download the repository key and display its fingerprint with GnuPG.

```sh
key=$(mktemp)
curl -fsSL https://ajhahnde.github.io/opaal-apt/opaal-archive-key.asc -o "$key"
gpg --show-keys --with-fingerprint "$key"
```

Follow the release notes link on the [APT repository page](https://ajhahnde.github.io/opaal-apt/).
Continue in the same shell only if the full fingerprint matches the one in
those notes.

```sh
sudo install -Dm644 "$key" /etc/apt/keyrings/opaal.asc
sudo tee /etc/apt/sources.list.d/opaal.sources >/dev/null <<'EOF'
Types: deb
URIs: https://ajhahnde.github.io/opaal-apt/
Suites: stable
Components: main
Signed-By: /etc/apt/keyrings/opaal.asc
Valid-Until-Max: 2592000
EOF
sudo apt update
sudo apt install opaal
```

### Build and install from source

Install Git, [Rust via rustup](https://rustup.rs/), and a C toolchain.
The repository pins the Rust toolchain in [rust-toolchain.toml](rust-toolchain.toml).

```sh
git clone https://github.com/ajhahnde/opaal.git
cd opaal
cargo install --locked --path crates/opaal-cli --bin opaal
cargo install --locked --path crates/opaal-lsp --bin opaal-language-server
```

Cargo builds both programs in release mode and installs them in
`~/.cargo/bin` by default. Make sure that directory is on your `PATH`.

## Run an example

From the repository root, check and run the
[example script](examples/readme_example.opaal).

```sh
opaal check examples/readme_example.opaal
opaal examples/readme_example.opaal
```

Explore the [learning guides](https://opaal-lang.org/learn/),
[documentation](https://opaal-lang.org/docs/), and [more examples](examples/).
See the [changelog](CHANGELOG.md) for release history.

## Build and contribute

The [development guide](DEVELOPMENT.md) covers source builds, testing, and
platform qualification. See [Contributing](CONTRIBUTING.md),
[Security](SECURITY.md), and [Releasing](RELEASING.md) for maintainer workflows.

---

OPAAL is licensed under the [Mozilla Public License 2.0](LICENSE), unless a
file states otherwise.
