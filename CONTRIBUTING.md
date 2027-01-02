# Contribution guide

Joining an unknown project can be difficult, even if you have some experience.<br />
This documentation will help you to setup `Nanocl` in development.<br />
Note: `Nanocl` heavily utilizes [ntex](https://ntex.rs) as **client** and **server**

## 📙 Table of Contents

* [Project Structure](#project-structure)
* [Installation](#installation)
  * [Ubuntu](#ubuntu)
  * [Rust](#rust)
* [Running](#running)
  * [Docker Compose](#docker-compose)
  * [CLI only](#cli-only)
* [Testing](#testing)
* [Useful Command](#useful-command)

## Project Structure

`Nanocl` is using a **mono repository structure**.<br />

```sh
bin # Binaries (executable)
├── nanocl # Nanocl CLI
│   └── src # Rust source code
│       ├── commands # Function that executes commands
│       ├── models # Data structure used for the project
│       └── utils # Utils functions for the project
├── nanocld # Nanocl DAEMON REST API
│   ├── migrations # SQL table definition to generate schema.rs with diesel
│   ├── specs # OpenApi specification
│   └── src # Rust source code
│       ├── models # Data structure and database model used for the project
│       ├── services # Function to accept http requests
│       └── utils # Utils functions for the project
├── ncdns # Nanocl Controller Daemon DNS REST API
│   ├── specs # OpenApi specification
│   ├── tests # Test configurations
│   └── src # Rust source code
├── ncproxy # Nanocl Controller Daemon PROXY REST API
│   ├── specs # OpenApi specification
│   ├── tests # Test configuration
│   └── src # Rust source code
├── ndns # Legacy dnsmasq runtime assets kept as source references
└── nproxy # Legacy nginx runtime assets kept as source references
crates # Shared Libraries
├── nanocl_error # Error utils used in the project
├── nanocl_stubs # Shared data structure mostly used as input and output of the DAEMON
├── nanocl_utils # A collection of utils used in the project
└── nanocld_client # A nanocld client
```

## Installation

Clone the repository:

```sh
git clone https://github.com/next-hat/nanocl
```

To build and run `Nanocl` you will need these dependencies

* [rust](https://www.rust-lang.org) 1.101.0 (pinned in `rust-toolchain.toml`)
* [docker](https://www.docker.com) >= 1.41

* gcc
* make
* openssl-dev

### Ubuntu

If you are running ubuntu, the following scripts will install the required dependencies:

```sh
./scripts/ubuntu.deps.sh
```

If you need docker:

```sh
./scripts/install_docker.ubuntu.sh
```

### Rust

To install rust

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Afterwards install rust devtools required to run `Nanocl`

```sh
./scripts/rust.deps.sh
```

## Running

Run these commands from the repository root. Use a local Docker engine
without an existing NanoCL installation. The installer reuses any NanoCL
system containers on that engine.

On Linux, make sure your user can run Docker without `sudo`. Add this entry
to `/etc/hosts` for the development CLI and tests.

```text
127.0.0.1 nanocl.internal
```

Build the development image and compile the services once, then start the stack.

```sh
./scripts/install_dev_image.sh
cargo make dev
```

For subsequent starts, run **`cargo make dev`**. It runs `nanocl install`
with [the local installer](./dev/installer.yml). Docker starts `nanocld` and,
on Docker Desktop, `ncvpnkit`. The daemon manages `ncproxy` and `ncdns` as
Cargoes. Each service runs `cargo watch` on its source directory.

Use `cargo make dev --minimal` to skip plugins or
`cargo make dev --plugins ncproxy` to install only the proxy.
Both commands leave previously installed plugins in place.

Open the [API explorer](http://localhost:8585/explorer/) or run
`cargo make run-cli version`. The development database lives in
`~/.nanocl_dev/state/store/nanocl.sqlite3`.

To remove the development containers and keep the state directory, run

```sh
cargo make run-cli uninstall -t ./dev/installer.yml
```

### Docker Compose

You can also start the daemon with Compose after building the development
image. Choose one startup method per Docker engine. On Docker Desktop use
`docker compose --profile vpnkit up -d`.

```sh
docker compose up -d
```

Once the API explorer opens, you can add both plugins. The root
[Statefile](./Statefile.yml) uses the same development manifests as
`cargo make dev`. Target the local daemon even if another CLI context is active.

```sh
HOST=http://127.0.0.1:8585 cargo make run-cli state apply
```

If you applied the plugins, remove them while the daemon is running.
Then stop Compose.

```sh
HOST=http://127.0.0.1:8585 cargo make run-cli state remove
docker compose --profile vpnkit down
```

### CLI only

To build just the CLI, run `cargo build --locked -p nanocl` from the repository root.
Selecting the package keeps the daemon’s Diesel and SQLite features out of the build.
Add `--features man-pages` to generate the manuals under `bin/nanocl/target/man`.
The packaging and documentation scripts use their own temporary output directories.

## Testing

Start the full development stack with `cargo make dev` and check the
`nanocl.internal` entry described under [Running](#running).

- Run all tests

  ```sh
  cargo make tests
  ```

- Run all tests with print output

  ```sh
  cargo make tests-debug
  ```

- Run only daemon tests

  ```sh
  cargo make tests-daemon
  ```

- Run only cli tests

  ```sh
  cargo make tests-cli
  ```

- Run only client tests
  ```sh
  cargo make tests-client
  ```

> [!IMPORTANT]
> If the tests failed and you need to cleanup the state you can use the following commands:
> ```sh
> cargo make docker-clean
> sudo rm -rf ~/.nanocl_dev
> ```

On test fails make sure to remove any resource or cargo still alive after tests

## Useful Command

Some useful command to know:

- lsns - list namespaces

  ```sh
  lsns
  ```

- nsenter - run program in different namespaces

  ```sh
  sudo nsenter -t 12267 -n ss -ltu
  ```

- Generate a nanocld client

  ```sh
  docker run --rm -v $(pwd):/local openapitools/openapi-generator-cli generate -g rust -i /local/specs/v1/swagger.json -o /local/client
  ```

## Version bumping

On version bump of api or proxy, example files have to be updated to the last version to avoid test failing
