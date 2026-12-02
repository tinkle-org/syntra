# Security policy

Report vulnerabilities privately to the `tinkle-org/syntra` maintainers.
Use [GitHub private vulnerability reporting](https://github.com/tinkle-org/syntra/security/advisories/new)
when available. If GitHub does not offer a private reporting form, contact a
maintainer privately before sharing details; do not open a public issue.
Identify the affected Rust crate or the `github.com/tinkle-org/syntra/go`
module, the version or commit, and a minimal reproduction without credentials
or private data.

For a wire-format issue, identify the encoding as well as the version: the
current Protobuf schema and the incompatible Bebop format from #54 both use
wire version 1. State whether the issue occurs in `syntra_core::decode_frame`,
the recovery decoder, or a carrier. Use synthetic input. A serialized
`ClientHello` contains the credential bytes even if its debug output omits them;
do not attach a live frame or traffic capture.
