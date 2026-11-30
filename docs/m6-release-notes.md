Paper v0.1.0 is a Linux source release. It installs the `paper` CLI and
`paperd` daemon together and runs interactive sheets in Veter.

## Install

Install Rust, GNU Make, a C compiler and linker, and CA certificates.
Build and install from the tested tag.

```sh
git clone --branch v0.1.0 https://github.com/alexeyden/paper.git
cd paper
make install
export PATH="$HOME/.local/bin:$PATH"
paper daemon start
paper
```

Open `paper` in Veter. Enter `/help` for the manual or `/login` to choose
ChatGPT plan sign-in, an OpenAI API key, or a DeepSeek API key. Choose
a model and check the billing mode before the first prompt. For automation,
use `paper -p PROMPT --output-format json` or `stream-json`.

## Upgrade and recover

Stop the old daemon and back up the Paper directories under your XDG
configuration and state roots. Run `make install`, then
`paper daemon start`, `paper doctor` and `paper ls`. Existing sessions
retain their saved model and billing route. Review a tool with outcome
unknown before retrying it. To roll back, stop the daemon and restore
both backup directories with the previous installed pair.

## Compatibility

The validation includes Arch Linux x86_64, Rust 1.95.0, path names containing
spaces, and an upgrade from the M5 checkout. Real graphical tests used
Veter and vmux at commit `6fa1d4327` on Xvfb. The separate host replay
uses Veter commit `bb496b56f9f2b0d3c8c1129d873eaf518b6422e1`. Bare
`paper` requires a VGE terminal. The M6 ChatGPT OAuth and billing checks
used fixtures.

See the [installation and recovery guide](https://github.com/alexeyden/paper/blob/v0.1.0/README.md)
and [validation results](https://github.com/alexeyden/paper/blob/v0.1.0/docs/m6-validation.md).
