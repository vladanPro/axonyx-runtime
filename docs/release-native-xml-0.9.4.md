# Runtime 0.9.4: compiled XML contract correction

Runtime 0.9.3 added the bounded XML response constructor, but the compiled
Binary route finalizer/validators still rejected its MIME type. This patch adds
the exact `application/xml; charset=utf-8` type to both Binary validation paths.
The public XML regression now crosses callback dispatch, finalization, borrowed
response validation and byte validation together, including exact UTF-8 bytes.
Size bounds, headers, error sanitization and existing MIME types are unchanged.

Use 0.9.4 for compiled XML routes. No core change, public enum variant, WASM ABI
or application deployment is part of this correction. Publication follows green
release gates; the earlier 0.9.3 package is not overwritten.
