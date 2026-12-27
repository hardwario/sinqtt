# Contributing to sinqtt

Thank you for helping. Questions, bug reports, ideas and pull requests are all welcome.

## Questions and ideas

Ask in [Discussions](https://github.com/hardwario/sinqtt/discussions). If you are not sure
whether something is a bug, ask there first.

## Reporting a bug

Open an [issue](https://github.com/hardwario/sinqtt/issues) with:

- the output of `sinqtt --version`, your operating system, and the MQTT broker and InfluxDB
  versions;
- the configuration, with passwords and tokens removed;
- an example message (topic and payload) and the point you expected;
- the log, ideally with `--debug`, which shows every message received and every line written.

Report a vulnerability privately, as described in [SECURITY.md](SECURITY.md).

## Changing the code

1. Fork the repository and create a branch from `main`.
2. Make the change, with tests: a unit test next to the code or an integration test in
   `tests/`. A bug fix needs a test that fails without it.
3. Run the checks that CI runs:

   ```bash
   cargo fmt --all -- --check
   cargo clippy --all-targets --all-features -- -D warnings
   cargo test
   ```

4. Describe user-visible changes in [CHANGELOG.md](CHANGELOG.md) under `[Unreleased]`, and in
   [README.md](README.md) when they change how sinqtt is used. New configuration options need
   validation, tests and documentation.
5. Open a pull request to `main`. Commit messages follow
   [Conventional Commits](https://www.conventionalcommits.org/) (`fix:`, `feat:`, `docs:`, ...).

[AGENTS.md](AGENTS.md) describes the code layout, the coding rules and the behaviour that must
not regress. It is written for coding agents but applies to everyone. If your change affects
how messages are processed, compare the CPU time before and after with the
[benchmark](bench/telegraf/README.md).

Configurations of the Python [mqtt2influxdb](https://github.com/hardwario/mqtt2influxdb) must
keep working. Any deliberate difference needs an entry in the changelog.

By contributing, you agree that your contributions are licensed under the
[MIT License](LICENSE).
