# turtton/cargo

> **This is turtton's downstream build of [huacnlee/cargo](https://github.com/huacnlee/cargo)**,
> itself a fork of [rust-lang/cargo](https://github.com/rust-lang/cargo). The
> behaviour below is the upstream fork's; this repository adds its own
> identification and Nix distribution. It is **not** the project at
> `huacnlee.github.io/cargo`, and it is installed through Nix only (see
> [Install](#install)).

**Stop deleting `target`.**

A drop-in Cargo fork for machines full of git worktrees and AI agents. They
share one build directory that stays under a size limit on its own, so you
never clean it and never rebuild from scratch. Install it and you are done:
there is nothing to configure.

Upstream project page: https://huacnlee.github.io/cargo/

![Disktree treemap of a home directory: ~/.cargo/targets is 41.7 GB of 99.5 GB, with 711.9 GB of the disk free.](website/public/disktree.webp)

The upstream author used it five days straight on their Linux and macOS computers, with no `target` cleaned and
no full disk. All Rust build output on this machine is 41.7 GB.

Why and how upstream built it: [the background](https://huacnlee.github.io/cargo/why/) and
[their posts on X](https://huacnlee.github.io/cargo/why/#posts).

**If the upstream project helps you, please [sponsor its author](https://github.com/sponsors/huacnlee).**

## 中文介绍

**不用再删 `target` 了。**

这是一个可以直接替换官方 Cargo 的分支，为同时跑大量 git worktree 和 AI Agent 的电脑而做。
所有 worktree 共用一个构建目录，它会自己控制在大小限制之内，所以不用清理，也不会再从头编译。
只需要安装，不需要任何配置。（turtton/cargo 只通过 Nix 分发，见 Install。）

上游作者在其 Linux 和 macOS 电脑上已经连续用了 5 天，没有清理过 `target`，磁盘也没有再占满。上面
截图这台电脑的全部 Rust 构建产物一共 41.7 GB。

上游为什么做、怎么做的，见[项目背景](https://huacnlee.github.io/cargo/zh-CN/why/)和[上游作者在 X 上的记录](https://huacnlee.github.io/cargo/zh-CN/why/#posts)。

**如果上游项目帮到了你，请[赞助其作者](https://github.com/sponsors/huacnlee)。**

## Install

turtton/cargo is distributed as a Nix flake. There is no installer script and
no binary release: `install.sh`, `install.ps1` and the `website/` directory
are kept only as upstream's files and are not used, built or published here.

Run it once, without installing:

```sh
nix run github:turtton/cargo -- --version
```

Install it into your profile:

```sh
nix profile install github:turtton/cargo
```

Or add it to a flake (`inputs.turtton-cargo.url = "github:turtton/cargo";`) and
use `inputs.turtton-cargo.packages.${system}.cargo`. Pin a revision with
`github:turtton/cargo/<commit>`. `x86_64-linux` and `aarch64-darwin` are built.

The flake's `nixConfig` lists a binary cache (attic) so that a build you have
not done yourself is fetched, not compiled. Nix asks before trusting it unless
you accept the flake config (`--accept-flake-config`) or already trust the
substituter. Without it, the first build compiles Cargo with its static
OpenSSL, curl and libgit2 (about the time of a Cargo release build).

The binary is built with the `all-static` feature and the toolchain pinned in
`flake.nix`; the version file `TURTTON_VERSION` names the release.

**It never updates itself.** The upstream fork checked GitHub releases in the
background and replaced `~/.cargo/bin/cargo`. That code is removed: this cargo
does not contact any release server, and `CARGO_FORK_AUTO_UPDATE` has no
effect. Update by changing the flake input (`nix flake update turtton-cargo`,
or `nix profile upgrade`).

Check which cargo is active:

```console
$ cargo -V
cargo 1.101.0 (ea4e34c28 2026-10-29) (turtton/cargo 0.103.0-9-turtton.9, https://github.com/turtton/cargo)
```

`cargo +nightly` and `rust-toolchain.toml` keep working when rustup is
installed next to it.

### macOS (aarch64-darwin)

The package targets macOS 14 or later on Apple silicon. It differs from the
Linux one in two ways that matter at run time:

- It links nixpkgs' libcurl dynamically (`curlMinimal`, a store output that
  comes with the package's closure: 9 store paths, about 90 MiB in all) next to
  libSystem, libobjc and the CoreFoundation, Foundation and Security
  frameworks. OpenSSL, libgit2, SQLite and zlib are built in. The upstream
  `all-static` feature does not make curl static on macOS.
- TLS verification stays on, and that libcurl does not use the system keychain.
  It reads a CA file through its OpenSSL, and `cargo fetch` works as is on
  macOS 15 with no CA setting at all (CI records that it does). A CA you added to the
  keychain only, such as a corporate proxy's, is not in that default bundle.
  Point cargo at a bundle that has it:

  ```sh
  export CARGO_HTTP_CAINFO=/path/to/ca-bundle.crt
  ```

  or `[http] cainfo = "..."` in `~/.cargo/config.toml`. A bundle that does not
  contain the issuer makes the download fail (CI checks that too); the package
  never turns verification off.

## CI and releases

- `ci.yml`: focused Linux checks (rustfmt, clippy, the library tests and the
  fork's testsuite modules) on every pull request and push to `main`.
- `nix.yml`: builds the Nix package for x86_64-linux and runs its install
  check; `build-darwin` does the same for aarch64-darwin on macos-15 (no
  secret, cache.nixos.org only) and checks the Mach-O linkage. A pull request, from a fork or not, never gets a secret or the attic
  cache; for Darwin it also rehearses the publish and verify steps against a
  local cache (`verify-darwin-rehearsal`). A push to `main` or a `v*` tag builds in a separate job, which also
  pushes the closures to the attic cache, and a following job fetches them from
  attic and cache.nixos.org into an empty store. The same two jobs exist for
  aarch64-darwin (`publish-darwin`, `verify-cache-darwin`, on macos-15); they do
  not depend on the Linux ones. All use the GitHub environment
  `attic-publish` and its secrets `TS_OAUTH_CLIENT_ID`, `TS_OAUTH_SECRET` and
  `ATTIC_TOKEN`; without them they build and check only.
- `main.yml` ("Full testsuite"): the upstream suite on every OS, started by
  hand or for a `release/**` branch or `v*` tag.
- `audit.yml`: `cargo deny` for changes to a manifest or lockfile.

No workflow creates a GitHub release or publishes a site: the upstream release
and website workflows were removed. A release is a `v<TURTTON_VERSION>` tag
(for example `v0.103.0-9-turtton.9`) that the maintainer pushes by hand.

## Results

[nsh](https://github.com/longbridge/nsh), a 525-crate workspace, dev build of
one binary on an 8-core Apple Silicon Mac, Rust 1.99 stable, no compiler
cache. Five fresh git worktrees of the same commit, built one after another,
one run:

| Worktree | Cargo | Disk, all worktrees | This fork | Disk, all worktrees |
|---|---:|---:|---:|---:|
| 1 | 111.4 s | 6.7 GB | 77.2 s | 3.7 GB |
| 2 | 106.4 s | 13.4 GB | 5.1 s | 4.0 GB |
| 3 | 108.6 s | 20.1 GB | 4.8 s | 4.4 GB |
| 4 | 93.8 s | 26.9 GB | 4.8 s | 4.8 GB |
| 5 | 87.6 s | 33.6 GB | 4.8 s | 5.1 GB |
| **Total** | **8.5 min** | **33.6 GB** | **1.6 min** | **5.1 GB** |

Cargo compiles everything again in each worktree. The fork compiles it once:
dependencies are shared, and so are your crates when their files are the
same, so each later worktree only links its binary. The shared build
directory stays under its size limit, twice the largest build of the last
day.

Editing and undoing in the second of two worktrees, median of three runs:

| Step | Cargo | This fork | Cargo, nightly | This fork, nightly ¹ |
|---|---:|---:|---:|---:|
| Edit a core crate | 9.1 s | 9.7 s | 10.4 s | 9.2 s |
| Edit it again | 8.7 s | 9.8 s | 11.8 s | 9.4 s |
| Undo the edit | 8.8 s | 3.4 s | 10.4 s | 3.2 s |
| Disk, both worktrees | 14 GB | 5.6 GB | 14 GB | 4.3 GB |

¹ Cranelift for your crates; Cargo uses LLVM.

An edit rebuilds about as fast as with Cargo on stable, up to a second
slower, including the first edit in a worktree that took every build from
another one. Undoing an edit, or switching back to a branch, reuses what was
built before.

### Across projects

Release builds of Cargo 1.99.0 and this fork, run one after another on the
same machine: nsh, then [mado](https://github.com/longbridge/mado) (a 330-crate
app in its own repository), then mado again from an empty build directory, as
a new worktree or `cargo clean` would start. One run each:

| Build | Cargo | This fork |
|---|---:|---:|
| nsh, first build | 207.9 s | 206.7 s |
| mado, first build after nsh | 513.8 s | 379.2 s |
| mado again, empty build directory | 513.8 s ¹ | 16.2 s |
| Disk after nsh and mado | 10.3 GB | 4.9 GB |

¹ Cargo compiles all 330 crates again, as in its first build; the fork
compiles 2 and takes the rest from `~/.cargo/targets/shared-deps/`.

mado builds its dependencies at `opt-level = 3` and nsh at 0, so the two share
almost nothing (1 of 330 crates); the fork is faster on mado's first build
because dependencies carry no debug info. The fork's 4.9 GB is both project
directories (2.3 GB and 0.4 GB) plus the shared dependencies (2.2 GB).

## What changes

- **One build directory per project.** Your crates build in
  `~/.cargo/targets/<name>-<hash>/`; the hash comes from the repository's
  `origin` remote (or, without one, its main `.git` directory), so every
  worktree, and every clone of the same repository, lands there wherever it is
  created.
  Binaries still appear in `./target`.
- **Fixed directories.** `./target` and `~/.cargo/targets` cannot be moved:
  `--target-dir`, `CARGO_TARGET_DIR`, `build.target-dir` and `build.build-dir`
  are ignored with a warning, so no flag, env var or tool can scatter build
  output elsewhere.
- **Dependencies are shared by every project.** Registry and git dependencies
  build once in `~/.cargo/targets/shared-deps/` and are reused by any project
  that needs the same version, features and profile, the way Go's build cache
  works. Projects that build them differently (another linker or
  `RUSTFLAGS`, other values of the variables a build script watches) keep a
  copy each instead of rebuilding each other's. `cargo check`, clippy, rust-analyzer and `cargo doc` use the same
  builds instead of checking each dependency again: after a build, a check
  only looks at your own crates.
  Sharing requires the same literal source paths and path-sensitive compiler
  settings too. A sandbox and host that spell `CARGO_HOME` differently use
  separate units even if their caches alias the same directory; paths are not
  canonicalized to force reuse. This prevents alternating fingerprints and
  conflicting-reader timeouts. Existing shared units rebuild once after this
  change; there is no pool migration.
  Documentation units also distinguish the consumer's output directory,
  output format and `doc.extern-map` settings. HTML is regenerated when a
  different unit last wrote the same local crate documentation; repeating
  the same settings is Fresh. Documentation is not a cross-project HTML cache.
- **Your own crates are shared by worktrees too.** A workspace crate is keyed
  by the content of its files instead of the checkout it is in, so a new
  worktree of the same commit reuses every crate another worktree built, and
  switching back to a branch reuses what it built before. Editing a test or a
  binary rebuilds only that target. A build script's run is shared too,
  by the content of what its `rerun-if-changed` and `rerun-if-env-changed`
  name. Crates whose build script prints neither, names the checkout or
  watches a missing file or Git's, and crates that read their own path
  (`env!("CARGO_MANIFEST_DIR")`), still build per worktree. Worktrees also
  share rustc's incremental caches, so the first edit in a new worktree is
  incremental too. For this rustc records `.` as
  the compile directory (`-Zremap-cwd-prefix=.`; on stable through
  `RUSTC_BOOTSTRAP=1` with no `#![feature]` allowed), so start a debugger
  from the workspace root.
- **It cleans itself.** After a build, at most once an hour, the project's
  units unused for a day are removed, then the least recently used ones until
  it fits twice its largest build of the last day. Shared dependencies are
  kept for 7 days, so a project you come back to after a weekend still finds
  them, and fit 50 GiB. Other projects are collected in the same pass, built
  again or not: one not built for a day loses its incremental caches, often
  most of its size (they only speed up the next edit; its builds stay, so
  coming back rebuilds nothing); one not built for 7 days (a deleted
  checkout, a repository you stopped working on, the worktree of a finished
  task) is removed whole; and all of them together fit 50 GiB, the least
  recently built going first, except those built in the last 6 hours, so
  moving between more projects than fit does not rebuild them over and over.
  When the disk has less than 5% free (at most 20 GiB), the least recently
  built projects go whatever their age: a full disk fails every build. On
  Windows, which this fork does not distribute, a project is never removed
  whole: it cannot be renamed while its lock file is open, and the collector
  does not drop the lock to retry.
  The units an edit replaces are removed right away, unless another worktree
  uses them. A shared dependency rebuilt because something below it changed
  (a `cargo update`, another project's lockfile, a new snapshot of a git
  dependency) keeps only its newest build for the week; the older ones go
  after a day. Directories in `CARGO_TARGET_TMPDIR` nothing wrote to for a
  day go too, and so do binaries in `./target` whose build unit was removed
  (they would otherwise keep its whole size), and so do `deps/`,
  `incremental/`, `build/` and `.fingerprint/` in `./target`, which only the
  stock Cargo writes, once nothing has written to them for an hour and no
  build holds the profile's `.cargo-build-lock`. Nothing a
  running build has locked is removed.
- **Order of a collection.** After every successful build, whatever
  `frequency` is, the units of your crates that the build superseded are
  removed. Then, for each build directory that is due: superseded variants of
  shared dependencies, stale incremental caches, units unused for too long
  (oldest first), and the least recently used ones while over the size limit.
- **Early release (opt-in).** By default a build protects every package it
  uses, so no unit of that package can be collected while it runs, and nothing
  protects what a command runs after the build. With the file
  `~/.cargo/targets/.cargo-gc-early-release` present when Cargo starts, a build
  protects only the units it uses, lets the other units of those packages be
  collected, and keeps its own until the command ends, `cargo test` and
  doctests included. On Linux the build that `cargo nextest` runs keeps its
  units, and keeps its project build directory from being removed as idle,
  until nextest ends. A script that runs `cargo nextest list` and then
  `exec`s `cargo nextest run` with that metadata can name itself as the
  process to follow by setting `CARGO_FORK_GC_PIN_OWNER=<its pid>` for the
  `list` command only; do not `export` it, or the units of every build stay
  pinned for as long as that shell lives. **Create the file only when every Cargo that uses that
  directory is 0.103.0-9-turtton.9 or later, and every build that started
  without the file has ended:** other Cargos ignore these protections and can
  lose units they are using. Likewise, delete it only after the builds that
  started with it have ended. Still unprotected in this mode: tests run after
  Cargo has exited (other than by `cargo nextest` on Linux, as above; running
  `cargo-nextest` directly, or giving `cargo nextest run` metadata that
  another command built earlier, is not covered), `cargo clean -p`, and, once
  Cargo and nextest have ended, the removal of a whole idle project. A `Blocking waiting for writer` line may appear briefly while a
  collection looks at a unit.
- **It checks free space before a build.** When the disk of the build
  directory has less than `build.gc.min-free` available (5% of the disk, at
  most 100 GiB, unless set), a build warns; below half of it, the build does
  not start. Nothing is removed by this check, and it applies even with
  `enabled = false`.
- **No duplicate object files on macOS.** Debuggers and backtraces read the
  objects inside each rlib, so the loose copies rustc leaves beside it are
  removed.
- **Worktrees build at the same time.** Fine-grained locking is on. When two
  builds need the same dependency at once, one compiles it and the other
  reuses the result, showing `Blocking` while it waits. Rarely, a build stops
  with an error containing `retry the build`: another build rebuilt a
  dependency after this one checked it, and running the same command again
  recovers.
- **Less debug info in dev builds.** Line tables for workspace members, none
  for dependencies. A `debug` setting in your profile still wins.
- **Metadata stored once on nightly.** An rlib normally carries a copy of its
  `.rmeta`; on a nightly rustc it no longer does (`-Zembed-metadata=no`, as
  upstream does for a nightly Cargo), about 30% off the shared dependencies.
- **Cranelift on nightly.** `cargo build` compiles local crates with Cranelift
  and runs the front end on up to 8 threads (`-Zthreads`). Tests and release
  builds keep LLVM.

All of these are defaults. To change one:

```toml
# ~/.cargo/config.toml
[build.gc]
max-size = "auto"     # or "15 GiB", "none"
shared-max-size = "50 GiB"  # shared dependencies; or "none"
projects-max-size = "50 GiB"  # all other projects together; or "none"
max-unused = "1 day"
shared-max-unused = "7 days"  # shared dependencies and idle projects
frequency = "1 hour"  # or "always", "never"
enabled = true
# min-free = "100 GiB"  # default: 5% of the disk, at most 100 GiB; or "none"
```

`CARGO_SHARED_DEPS=0` keeps dependencies in the project's build directory;
`CARGO_CHECK_SHARED_DEPS=0` only checks them in `cargo check`;
`CARGO_SHARE_WORKSPACE_UNITS=0` builds your crates per worktree;
`CARGO_DEV_CRANELIFT=0` keeps LLVM on nightly; `CARGO_RUSTC_THREADS=1` makes
the front end single-threaded.

---

# Cargo

Cargo downloads your Rust project’s dependencies and compiles your project.

**To start using Cargo**, learn more at [The Cargo Book].

**To start developing Cargo itself**, read the [Cargo Contributor Guide].

[The Cargo Book]: https://doc.rust-lang.org/cargo/
[Cargo Contributor Guide]: https://rust-lang.github.io/cargo/contrib/

> The Cargo binary distributed through with Rust is maintained by the Cargo
> team for use by the wider ecosystem.
> For all other uses of this crate (as a binary or library) this is maintained
> by the Cargo team, primarily for use by Cargo and not intended for external
> use (except as a transitive dependency). This crate may make major changes to
> its APIs.


## Compiling from Source

### Requirements

Cargo requires the following tools and packages to build:

* `cargo` and `rustc`
* A C compiler [for your platform](https://github.com/rust-lang/cc-rs#compile-time-requirements)
* `git` (to clone this repository)

**Other requirements:**

The following are optional based on your platform and needs.

* `pkg-config` — This is used to help locate system packages, such as `libssl` headers/libraries. This may not be required in all cases, such as using vendored OpenSSL, or on Windows.
* OpenSSL — Only needed on Unix-like systems and only if the `vendored-openssl` Cargo feature is not used.

  This requires the development headers, which can be obtained from the `libssl-dev` package on Ubuntu or `openssl-devel` with apk or yum or the `openssl` package from Homebrew on macOS.

  If using the `vendored-openssl` Cargo feature, then a static copy of OpenSSL will be built from source instead of using the system OpenSSL.
  This may require additional tools such as `perl` and `make`.

  On macOS, common installation directories from Homebrew, MacPorts, or pkgsrc will be checked. Otherwise it will fall back to `pkg-config`.

  On Windows, the system-provided Schannel will be used instead.

  LibreSSL is also supported.

**Optional system libraries:**

The build will automatically use vendored versions of the following libraries. However, if they are provided by the system and can be found with `pkg-config`, then the system libraries will be used instead:

* [`libcurl`](https://curl.se/libcurl/) — Used for network transfers.
* [`libgit2`](https://libgit2.org/) — Used for fetching git dependencies.
* [`libssh2`](https://www.libssh2.org/) — Used for SSH access to git repositories.
* [`libz`](https://zlib.net/) (AKA zlib) — Used by the above C libraries for data compression. (Rust code uses [`zlib-rs`](https://github.com/trifectatechfoundation/zlib-rs) instead.)

It is recommended to use the vendored versions as they are the versions that are tested to work with Cargo.

### Compiling

First, you'll want to check out this repository

```
git clone https://github.com/rust-lang/cargo.git
cd cargo
```

With `cargo` already installed, you can simply run:

```
cargo build --release
```

## Adding new subcommands to Cargo

Cargo is designed to be extensible with new subcommands without having to modify
Cargo itself. See [Custom subcommands] for more details and the [Cargo Plugins
category] on crates.io for a list of community-developed subcommands.

[Custom subcommands]: https://doc.rust-lang.org/cargo/reference/external-tools.html#custom-subcommands
[Cargo Plugins category]: https://crates.io/categories/development-tools::cargo-plugins


## Releases

turtton/cargo publishes no GitHub release assets: the release is the
`TURTTON_VERSION` file, and the Nix flake is the distribution.

Upstream Cargo releases coincide with Rust releases.
High level release notes are available as part of [Rust's release notes][rel].
Detailed release notes are available in the [changelog].

[rel]: https://github.com/rust-lang/rust/blob/master/RELEASES.md
[changelog]: https://doc.rust-lang.org/nightly/cargo/CHANGELOG.html

## Reporting issues

Found a bug? We'd love to know about it!

Please report all issues on the GitHub [issue tracker][issues].

[issues]: https://github.com/rust-lang/cargo/issues

## Contributing

See the **[Cargo Contributor Guide]** for a complete introduction
to contributing to Cargo.

Code documentation: <https://doc.rust-lang.org/nightly/nightly-rustc/cargo/>

## More projects

- [Disktree](https://huacnlee.github.io/disktree/) — A native disk-space explorer for macOS and Linux. See what fills your disk as a nested treemap, and review every path before removing anything.
- [Omasend](https://huacnlee.github.io/omasend/) — A native LocalSend client. Share files, folders, screenshots, and text over your local network, with no account or cloud upload.
- [Omamail](https://huacnlee.github.io/omamail/) — A native email and calendar app with multiple accounts and keyboard navigation. Runs as an Omarchy plugin or a standalone desktop app.
- [Noop](https://huacnlee.github.io/noop/) — Your own AI team. Claude Code and Codex agents on your own computers do the daily work and only ask when something really needs you.
- [omarchy-mihoro](https://github.com/huacnlee/omarchy-mihoro) — An Omarchy bar panel for Mihoro. Monitor your proxy, switch between Rule, Global, and Direct modes, and manage subscriptions.
- [omarchy-which-key](https://github.com/huacnlee/omarchy-which-key) — Which Key for the desktop. Hold Super to see a shortcut guide drawn from your active Omarchy and Hyprland keybindings.

## License

Cargo is primarily distributed under the terms of both the MIT license
and the Apache License (Version 2.0).

See [LICENSE-APACHE](LICENSE-APACHE) and [LICENSE-MIT](LICENSE-MIT) for details.

### Third party software

This product includes software developed by the OpenSSL Project
for use in the OpenSSL Toolkit (https://www.openssl.org/).

In binary form, this product includes software that is licensed under the
terms of the GNU General Public License, version 2, with a linking exception,
which can be obtained from the [upstream repository][1].

See [LICENSE-THIRD-PARTY](LICENSE-THIRD-PARTY) for details.

[1]: https://github.com/libgit2/libgit2

