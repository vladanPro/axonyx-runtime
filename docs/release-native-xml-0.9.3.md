# Native XML responses: runtime 0.9.3 candidate

Additive constructor `AxNativeBinaryResponse::xml(Vec<u8>)` provides bounded
UTF-8 XML through existing explicit native response registrations and GET/Binary
routes. The public `AxNativeBinaryType` enum is unchanged: adding a variant there
would break downstream exhaustive matches and would not be a safe patch.

XML uses `application/xml; charset=utf-8` and inline disposition. Existing
no-store, nosniff, same-origin headers, maximum 8 MiB body, registration-specific
limits, GET-only dispatch and callback error sanitization remain unchanged.
Callbacks own publication/activation checks and well-formed escaped XML. The
constructor verifies UTF-8, not XML structure; it never parses DTDs or resolves
external entities. It is not a new arbitrary-header or raw-response escape hatch.

Core 0.9.1, CLI, macros, browser assets and WASM ABI are unchanged. Release only
the runtime after required CI and package checks. This document is preparation,
not evidence of publication or a Legura deployment.
