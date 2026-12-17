# Highlight.js browser bundle

`highlight.min.js` is the unmodified common browser bundle from
[`@highlightjs/cdn-assets` 11.13.0](https://github.com/highlightjs/cdn-release/tree/11.13.0),
distributed under the accompanying BSD-3-Clause license. It is embedded in the Kanzo binary
and only loaded by the code preview worker. No network request to a CDN is made at runtime.

To update, use the upstream npm tarball for the selected version, verify its integrity against
the registry metadata, and copy the unmodified `highlight.min.js` and `LICENSE` from the tarball.
