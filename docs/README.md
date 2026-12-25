# drover docs

The focused docs for drover, reviewed in pull requests like the code. Start with the [README](../README.md).

## Using drover

- [Workflow](workflow.md): how an issue becomes a merge, in one diagram, and what each check is for.
- [Commands](commands.md): every CLI command, the background service and self-update.
- [Configuration](configuration.md): `drover.toml`, repos, stages, heavy build slots, stalled lanes and account
  rotation, self-update, Web Push and iOS pushes.
- [HTTP API](api.md): the batch fields of the status, the pets, the iOS push endpoints, their payloads and the relay contract.
- [MCP server](mcp.md): the stdio and HTTP transports, agent keys and the 24 tools.
- [Operations](operations.md): `doctor`, `waiting`, `amend`, `land`, `clean`, `triage` and `lessons` in depth.
- [Jobs](jobs.md): job timers and lanes, and the built-in `nightly`, `rethink` and `hotspots` jobs.

## The project

- [Contributing](../CONTRIBUTING.md): how issues and pull requests work, and the local gates.
- [Security](../SECURITY.md): reporting a vulnerability, and the security model.
- [Changelog](../CHANGELOG.md).
- [Architecture notes](../.drover/docs.md): what each crate does.
- [Rules](../.drover/rules.md): the rules every change follows, and the gate that enforces each.
- [Logo](../assets/logo/drover.svg): the drover horse, flat on dark slate.
