# Contributing to jig

Read this before you write code: **a pull request on this repository cannot be merged.** GitHub holds an export of the
jig trunk, which lives on [jighub](https://jighub.dev/jighub-dev/Jig). Each release replaces the whole content of
`main`, so the trunk is also ahead of what you see here.

## Bugs and ideas

Open an issue here. Issues are public: leave out keys, personal data and private code. Do not report a security problem
in an issue: [SECURITY.md](SECURITY.md) says how to send it in private.

## Build

You need macOS or Linux (on Windows, WSL2), [rustup](https://rustup.rs), a C compiler and Git (some tests run it).
The commands below were run on macOS; on Linux only the build, format and lint ones were. `rust-toolchain.toml` pins the Rust version. On Debian or Ubuntu,
[docs/LINUX.md](docs/LINUX.md) lists the packages (`build-essential pkg-config bubblewrap procps`, and `attr` for one
test).

```sh
git clone https://github.com/jighub-dev/jig && cd jig
cargo build --release -j 3
```

## Test

```sh
ulimit -n 10240        # macOS only: raises the default limit of 256 open files
cargo fmt --check
cargo clippy --workspace --all-targets -j 3 -- -D warnings
cargo test --workspace -j 3 -- --test-threads=3
```

Keep `-j 3` and `--test-threads=3`: the tests start real `jigd` processes. For one crate, use `cargo test -p <crate>`
with the same limits. The whole suite takes about half an hour on a 10-core Mac. A few tests measure time and can fail
on a busy machine: run a failed one again on its own. A change comes with a test that fails without it.

## Send a change

The way in without write permission is a **proposal** on jighub. A member reviews and merges it, and it goes in with
your authorship (`jig log` shows you as the declared author and the member as the one who landed it). A proposal brings
one thing, its test and the why.

> Installing jig and `jh` and getting the folder (steps 2 and 3) were run on Linux without an account. Creating the
> account, logging in and sending the proposal were tried from macOS on a separate jighub installation, not on
> jighub.dev. If a step fails for you, open an issue here and say which.

1. Create an account at https://jighub.dev (in the browser).
2. Install jig and `jh`, jighub's client. `jh` speaks English or Spanish; its command names are Spanish.

   ```sh
   curl -fsSL https://jighub.dev/install.sh | sh       # jig, into ~/.jig/bin
   curl -fsSL https://jighub.dev/jh/install.sh | sh    # jh, into ~/.local/bin
   export PATH="$HOME/.jig/bin:$HOME/.local/bin:$PATH"
   ```

3. Get a working folder from the trunk, not from the GitHub clone. No login is needed:

   ```sh
   export JIG_AGENT=<your-name>
   jig clone https://jighub.dev/jighub-dev/jig
   cd "$(jig --server https://jighub.dev --project jighub-dev.jig-2 start "what you will change" | head -1)"
   ```

4. Change, build and test in that folder, then log in (`entrar`) and open the proposal (`propuesta abrir`):

   ```sh
   jh entrar https://jighub.dev
   jh propuesta abrir jighub-dev/Jig --titulo "What changes" --texto "Why, and how you tested it" --carpeta .
   ```

   `jh entrar` shows a code. Type it at https://jighub.dev/dispositivo, press **To propose changes** («Para proponer
   cambios»), tick this project and approve: on a new account nothing comes ticked. To send a new version:
   `jh propuesta version jighub-dev/Jig <number> --de <version> --carpeta .`

Everything you send is public, task names and messages included.

If you cannot use jighub, open an issue that describes the change.
