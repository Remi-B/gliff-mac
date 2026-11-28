# Third-party notices

This application's source is MIT licensed; see `LICENSE`.

The `vendor/gliff` Git submodule contains
[Gliff by its upstream contributors](https://github.com/omacom/gliff), distributed
under the MIT license. Its original notice, including **Copyright (c) 2026 Kevin
McConnell**, remains in `vendor/gliff/LICENSE`. Do not replace or remove it.

The initial app links upstream protocol/transport crates through Cargo path
dependencies. The application does not maintain copies of the Linux client/server.
`upstream-revision` records the vendored source used by each build.

The personal-install bundle includes the original upstream license as
`LICENSE-Gliff-Upstream`. The packaging check requires the unmodified upstream
checkout recorded in `upstream-revision`.

Cargo and Swift dependencies retain their own licenses. A complete notice
inventory from the resolved release dependencies is future work for public
distribution.
