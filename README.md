# miden-verify

Verify Miden accounts and notes from the command-line.

> [!WARNING]
> This tool is still a work in progress.

The `miden-verify` CLI allows Miden accounts and notes verification, give it a deployed account address or note ID and a Miden project path (a MASM project with a `miden-project.toml`) and it will re-assemble the project and verify that it matches the on-chain Miden Assembly.

## Usage

`miden-verify` 0.9.0 targets Miden 0.19 (`miden-protocol` 0.19.0).

Install it with [midenup](https://github.com/0xMiden/midenup), which runs it as `miden verify`, or from crates.io:

```
cargo install miden-verify
```

Installed from crates.io the command is `miden-verify`, with the same arguments as `miden verify` below. A midenup channel ships the version of `miden-verify` its manifest names, which can be older than the latest release.

### Verifying a contract

Pass the account ID (or address) of the deployed account:

```
miden verify 0x2d719c50f6bfa3113cb6960d5ba6d7 --project-path ~/miden-verify/project-template/counter-contract
```

You can also pass a bech32 account address, which carries its own network ID:

```
miden verify mtst1aqkhr8zs76l6xyfuk6tq6kax6uuts82p --project-path ~/miden-verify/project-template/counter-contract
```

### Verifying a note with dependencies

When the project path contains several packages (the entrypoint package and its dependencies), point `--project-path` at the top-level directory and select the entrypoint package with `--entrypoint`:

```
miden verify 0xa1eebb1da617de82a9b3fdc8d7151c2e1161ea9f76834981d8914fa97086685f --project-path ~/miden-verify/project-template --entrypoint counter-note
```

A note ID carries no network, so a note is looked up on `--network-id` (`mtst` by default).

### What the result means

| Output                         | Meaning                                                                               | Exit code |
| ------------------------------ | ------------------------------------------------------------------------------------- | --------- |
| `successfully verified`        | The project matches on-chain and the verifier recorded it.                            | 0         |
| `already verified`             | The project matches on-chain and was already recorded: nothing new is recorded.       | 0         |
| `could not be verified`        | The project assembles but does not match on-chain.                                    | 1         |
| `Error: verifier returned ...` | The request was refused (a project that does not assemble, an unknown ID, see below). | 1         |

### What the verifier accepts

- An account is verified one package at a time: a package (an account component) verifies when all its account procedures are in the account. Run `miden verify` once per package of an account made of several.
- Standard code is never verified, whatever project is sent: an account made of standard components alone (a basic wallet, a faucet), or a standard note such as P2ID. A copy of their source is answered `could not be verified`.
- The project must hold the code of every procedure it invokes, in its own sources or a path dependency's. One that invokes a procedure by MAST root without its code is refused with an error that names the roots, even when it matches.
- The uploaded files must fit in a request of 1 MB.

### Rust projects

Projects written in Rust for the Miden compiler (`cargo-miden`) are no longer supported: the verifier only re-assembles MASM projects. `miden-verify` 0.7.0 is the last version that uploaded Rust projects, and the verifier no longer accepts them.

### Options

- `<RESOURCE_ID>` Account address, account ID or note ID (required).
- `--network-id <NETWORK_ID>` Network ID (mtst/mdev/mm, defaults to `mtst`). An account address carries its own network, which is used instead; an account ID or a note ID is looked up on this one.
- `--project-path <PROJECT_PATH>` Top-level project directory containing the entrypoint package and its dependencies (defaults to the current working directory). The CLI uploads every `miden-project.toml` and `*.masm` file found in the tree (`target/` and hidden directories are skipped).
- `--entrypoint <ENTRYPOINT>` Entrypoint package relative to `PROJECT_PATH` identifying the main package (defaults to `.`).
- `--verifier-url <VERIFIER_URL>` Verification API endpoint (defaults to `https://miden-source-code-verification-api-registry.walnut.dev`).

### When the verifier is busy

A verifier that is busy, or whose verifications are paused, answers `503`: `miden-verify` waits the time it asks for and sends the request again, up to three times. The verifier also limits verifications per client address (30 a minute): past that it answers `429`, which is reported with the time to wait and not sent again.

## License

MIT
