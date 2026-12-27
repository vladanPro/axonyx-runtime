pub mod backend;
pub mod csrf_http;
pub mod form_result;
pub mod input;
pub mod login_throttle;
pub mod mutation_security;
pub mod native;
pub mod native_response;
pub mod password;
#[cfg(test)]
mod public_native_response_tests;
pub mod server;
pub mod session;
#[cfg(feature = "storage")]
pub mod storage;
pub mod translation;
pub mod validation;

/// Generates a server-owned identifier, not a session or authentication token.
pub fn new_uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

use std::cell::RefCell;
use std::collections::BTreeMap;

use axonyx_core::ax_ast_prelude::{
    AxBinaryOp, AxBody, AxComponent, AxDocument, AxExpr, AxFloat, AxHead, AxHeadTag, AxPipeline,
    AxPipelineStage, AxProp, AxStatement, AxUnaryOp,
};
use axonyx_core::ax_backend_lowering::AxBackendLowerError;
use axonyx_core::ax_backend_lowering_prelude::{
    ax_step_uses_auth_subject, lower_backend_document, AxFieldPlan, AxFunctionPlan, AxHandlerKind,
    AxHandlerPlan, AxHookPhasePlan, AxQueryFilterOpPlan, AxQueryModePlan,
    AxQueryOrderDirectionPlan, AxQueryPlan, AxQuerySourcePlan, AxReturnPlan, AxRustExpr,
    AxStepPlan, AxTransactionOperationPlan, AxValuePlan,
};
use axonyx_core::ax_backend_parser::AxBackendParseError;
use axonyx_core::ax_backend_parser_prelude::parse_backend_ax;
use axonyx_core::ax_lowering::{take_scoped_head, AxLowerError};
use axonyx_core::ax_lowering_prelude::{
    lower_document_with_head, lower_document_with_scope_and_imports, AxImportResolver, AxValue,
};
use axonyx_core::ax_parser_auto::AxAutoParseError;
use axonyx_core::ax_parser_auto_prelude::parse_ax_auto;
use axonyx_core::ax_types::prelude::{AxDataContext, AxJsonValidationError, AxRecordType, AxType};
use axonyx_core::prelude::{Attribute, AxNode};
use axonyx_core::{AxonyxIr, SourceKind, TransformKind, ViewKind};
use serde::{Deserialize, Serialize};
use serde_json::json;
use thiserror::Error;

pub use backend::prelude as backend_prelude;
pub use serde;
pub use server::prelude as server_prelude;
pub use session::prelude as session_prelude;
#[cfg(feature = "storage")]
pub use storage::prelude as storage_prelude;

pub const AX_STATE_WASM_PATH: &str = "/_ax/runtime/axonyx-state-v2.wasm";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AxApiResponseValidationMode {
    Off,
    #[default]
    Development,
    Always,
}

impl AxApiResponseValidationMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "development" => Some(Self::Development),
            "always" => Some(Self::Always),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Development => "development",
            Self::Always => "always",
        }
    }

    pub fn enabled(self, development: bool) -> bool {
        matches!(self, Self::Always) || (development && matches!(self, Self::Development))
    }
}

#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum AxApiResponseValidationError {
    #[error("successful Binary response requires status 200, an allowed binary MIME and 1..=8 MiB bytes")]
    InvalidBinaryResponse,
    #[error("invalid API return contract `{contract}`: {message}")]
    InvalidContract { contract: String, message: String },
    #[error("successful API response for `{contract}` must use a JSON content type, found `{content_type}`")]
    NonJsonResponse {
        contract: String,
        content_type: String,
    },
    #[error("successful API response for `{contract}` contains invalid JSON: {message}")]
    InvalidJson { contract: String, message: String },
    #[error("API response does not satisfy `{contract}`: {source}")]
    ContractMismatch {
        contract: String,
        #[source]
        source: AxJsonValidationError,
    },
}

/// Safe route-boundary error, excluding native callback/configuration diagnostics.
pub fn private_binary_failure() -> server::AxHttpResponse {
    native_response::private_error(native_response::AxNativeResponseError::Unavailable)
}

/// Enforce private headers and closed failure bodies even on route guard exits.
pub fn finalize_private_binary_response(
    mut response: server::AxHttpResponse,
) -> server::AxHttpResponse {
    use native_response::{private_error, private_headers, AxNativeResponseError};
    if response.status != 200 {
        return private_error(match response.status {
            403 => AxNativeResponseError::Forbidden,
            404 => AxNativeResponseError::NotFound,
            _ => AxNativeResponseError::Unavailable,
        });
    }
    response.set_cookies.clear();
    let response = private_headers(response);
    if validate_private_binary_response(&response).is_err() {
        return private_binary_failure();
    }
    response
}

/// Validate the binary contract without copying or JSON-encoding the body.
pub fn validate_private_binary_response(
    response: &server::AxHttpResponse,
) -> Result<(), AxApiResponseValidationError> {
    if !(200..300).contains(&response.status) {
        return Ok(());
    }
    let size = response
        .body
        .chunks_iter()
        .try_fold(0usize, |size, chunk| size.checked_add(chunk.len()));
    if response.status != 200
        || !matches!(size, Some(1..=native_response::MAX_NATIVE_BINARY_BYTES))
        || !matches!(
            response.content_type.as_str(),
            "image/png"
                | "image/jpeg"
                | "application/octet-stream"
                | "application/xml; charset=utf-8"
        )
        || response.header_value("Cache-Control") != Some("private, no-store")
        || response.header_value("X-Content-Type-Options") != Some("nosniff")
        || !response.set_cookies.is_empty()
    {
        return Err(AxApiResponseValidationError::InvalidBinaryResponse);
    }
    Ok(())
}

pub fn validate_api_response_bytes(
    status: u16,
    content_type: &str,
    body: &[u8],
    contract: &str,
    context: &AxDataContext,
) -> Result<(), AxApiResponseValidationError> {
    if contract.trim() == "Binary" {
        if !(200..300).contains(&status) {
            return Ok(());
        }
        if status != 200
            || body.is_empty()
            || body.len() > native_response::MAX_NATIVE_BINARY_BYTES
            || !matches!(
                content_type,
                "image/png"
                    | "image/jpeg"
                    | "application/octet-stream"
                    | "application/xml; charset=utf-8"
            )
        {
            return Err(AxApiResponseValidationError::InvalidBinaryResponse);
        }
        return Ok(());
    }
    if !(200..300).contains(&status) || status == 204 {
        return Ok(());
    }
    if !is_json_content_type(content_type) {
        return Err(AxApiResponseValidationError::NonJsonResponse {
            contract: contract.to_string(),
            content_type: content_type.to_string(),
        });
    }
    let expected = parse_api_return_contract(contract)?;
    let value = serde_json::from_slice(body).map_err(|error| {
        AxApiResponseValidationError::InvalidJson {
            contract: contract.to_string(),
            message: error.to_string(),
        }
    })?;
    context.validate_json(&expected, &value).map_err(|source| {
        AxApiResponseValidationError::ContractMismatch {
            contract: contract.to_string(),
            source,
        }
    })
}

fn is_json_content_type(content_type: &str) -> bool {
    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or(content_type)
        .trim();
    media_type.eq_ignore_ascii_case("application/json")
        || media_type.to_ascii_lowercase().ends_with("+json")
}

fn parse_api_return_contract(contract: &str) -> Result<AxType, AxApiResponseValidationError> {
    let contract = contract.trim();
    if let Some(inner) = contract.strip_suffix('?') {
        if inner.trim().is_empty() {
            return Err(AxApiResponseValidationError::InvalidContract {
                contract: contract.to_string(),
                message: "optional shorthand requires an inner type".to_string(),
            });
        }
        return Ok(AxType::optional(parse_api_return_contract(inner)?));
    }
    if let Some(inner) = contract.strip_suffix("[]") {
        return Ok(AxType::list(parse_api_return_contract(inner)?));
    }
    for (wrapper, wrap) in [
        ("List", AxType::list as fn(AxType) -> AxType),
        ("Optional", AxType::optional as fn(AxType) -> AxType),
    ] {
        if let Some(inner) = contract
            .strip_prefix(&format!("{wrapper}<"))
            .and_then(|value| value.strip_suffix('>'))
        {
            return Ok(wrap(parse_api_return_contract(inner)?));
        }
    }

    let parsed = match contract {
        "String" | "string" => AxType::String,
        "Bool" | "Boolean" | "bool" | "boolean" => AxType::Bool,
        "Number" | "number" | "f64" | "float" => AxType::Number,
        "i64" | "u64" | "int" | "integer" => AxType::Int,
        "Json" => AxType::Json,
        "Null" => AxType::Void,
        name if is_api_type_identifier(name) => AxType::record(name),
        _ => {
            return Err(AxApiResponseValidationError::InvalidContract {
                contract: contract.to_string(),
                message: "expected a built-in type, named type, List<T>, Optional<T>, or T[]"
                    .to_string(),
            });
        }
    };
    Ok(parsed)
}

fn is_api_type_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|char| char.is_ascii_alphanumeric() || char == '_')
}

pub fn ax_state_wasm_bytes() -> &'static [u8] {
    include_bytes!("../assets/axonyx-state-v2.wasm")
}

pub fn route_hooks_from_handler_plan(handler: &AxHandlerPlan) -> Vec<server::AxRouteHook> {
    handler
        .steps
        .iter()
        .filter_map(|step| {
            let AxStepPlan::Hook { phase, value } = step else {
                return None;
            };
            let phase = match phase {
                AxHookPhasePlan::Before => server::AxMiddlewarePhase::Before,
                AxHookPhasePlan::After => server::AxMiddlewarePhase::After,
            };
            Some(server::AxRouteHook::new(phase, value.code.clone()))
        })
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RenderPlan {
    pub source: String,
    pub layout: LayoutPlan,
    pub view: ViewPlan,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LayoutPlan {
    pub kind: String,
    pub columns: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ViewPlan {
    pub component: String,
    pub props: serde_json::Value,
}

pub fn execute(ir: &AxonyxIr) -> RenderPlan {
    let source = match &ir.source.kind {
        SourceKind::Collection { name } => name.clone(),
    };

    let mut columns = 1;
    for transform in &ir.transforms {
        match transform.kind {
            TransformKind::Grid { columns: c } => columns = c,
        }
    }

    let component = match &ir.view.kind {
        ViewKind::Card => "Card".to_string(),
        ViewKind::Named { name } => name.clone(),
    };

    RenderPlan {
        source,
        layout: LayoutPlan {
            kind: "grid".to_string(),
            columns,
        },
        view: ViewPlan {
            component,
            props: json!({
                "runtime": "axonyx-runtime-v1",
            }),
        },
    }
}

pub fn execute_json(ir_json: &str) -> Result<RenderPlan, serde_json::Error> {
    let ir: AxonyxIr = serde_json::from_str(ir_json)?;
    Ok(execute(&ir))
}

#[derive(Debug, Error)]
pub enum PreviewError {
    #[error("failed to parse .ax file")]
    Parse(#[from] AxAutoParseError),
    #[error("failed to parse backend .ax file")]
    BackendParse(#[from] AxBackendParseError),
    #[error("failed to lower backend .ax file")]
    BackendLower(#[from] AxBackendLowerError),
    #[error("failed to lower .ax file")]
    Lower(#[from] AxLowerError),
    #[error("failed to execute preview runtime: {message}")]
    Runtime { message: String },
    #[error("access denied")]
    AccessDenied { status: u16 },
    #[error("resource not found")]
    NotFound,
    #[error("page query redirect")]
    PageRedirect { location: String, status: u16 },
    #[error("invalid request input `{field}`")]
    InvalidInput { field: String },
}

impl From<backend::AxRuntimeError> for PreviewError {
    fn from(error: backend::AxRuntimeError) -> Self {
        if let backend::AxRuntimeError::PageRedirect { location, status } = error {
            return Self::PageRedirect { location, status };
        }
        if matches!(error, backend::AxRuntimeError::NotFound) {
            return Self::NotFound;
        }
        if let backend::AxRuntimeError::InvalidInput { field } = error {
            return Self::InvalidInput { field };
        }
        if let Some(status) = error.access_denial_status() {
            return Self::AccessDenied { status };
        }
        Self::Runtime {
            message: error.to_string(),
        }
    }
}

pub fn preview_ax_page(ax_source: &str) -> Result<String, PreviewError> {
    preview_ax_app(None, ax_source)
}

/// Compose the complete document during Melt using the normal layout rules.
pub fn compose_compiled_page_document(
    layout_sources: &[&str],
    page_source: &str,
) -> Result<AxDocument, PreviewError> {
    compose_page_document(layout_sources, page_source, false)
}

pub fn compose_localized_page_document(
    layout_sources: &[&str],
    page_source: &str,
) -> Result<AxDocument, PreviewError> {
    compose_page_document(layout_sources, page_source, true)
}

fn compose_page_document(
    layout_sources: &[&str],
    page_source: &str,
    i18n: bool,
) -> Result<AxDocument, PreviewError> {
    let parse = |source, index| {
        let mut document = parse_ax_auto(source)?;
        if i18n {
            translation::lower_bound_translators(&mut document, index).map_err(|error| {
                PreviewError::Runtime {
                    message: error.to_string(),
                }
            })?;
        }
        Ok::<_, PreviewError>(document)
    };
    let mut document = parse(page_source, 0)?;
    for (index, source) in layout_sources.iter().enumerate().rev() {
        document = compose_layout_with_page(parse(source, index + 1)?, document, index + 1);
    }
    Ok(document)
}

pub fn render_compiled_page_document(
    document_json: &str,
    import_sources: &[(&str, &str)],
    request_target: &str,
    route_params: &BTreeMap<String, String>,
    loader_values: &BTreeMap<String, serde_json::Value>,
    form_result: Option<&form_result::AxFormResult>,
) -> Result<String, PreviewError> {
    AxCompiledPageRender {
        document_json,
        import_sources,
        request_target,
        route_params,
        loader_values,
        form_result,
    }
    .render_document(None)
}

pub fn render_compiled_page_fragment(
    document_json: &str,
    import_sources: &[(&str, &str)],
    request_target: &str,
    route_params: &BTreeMap<String, String>,
    loader_values: &BTreeMap<String, serde_json::Value>,
) -> Result<String, PreviewError> {
    render_compiled_page_fragment_with_form(
        document_json,
        import_sources,
        request_target,
        route_params,
        loader_values,
        None,
    )
}

pub fn render_compiled_page_fragment_with_form(
    document_json: &str,
    import_sources: &[(&str, &str)],
    request_target: &str,
    route_params: &BTreeMap<String, String>,
    loader_values: &BTreeMap<String, serde_json::Value>,
    form_result: Option<&form_result::AxFormResult>,
) -> Result<String, PreviewError> {
    AxCompiledPageRender {
        document_json,
        import_sources,
        request_target,
        route_params,
        loader_values,
        form_result,
    }
    .render_fragment(None)
}

/// Inputs for one compiled SSR render. The optional translator is request-local.
pub struct AxCompiledPageRender<'a> {
    pub document_json: &'a str,
    pub import_sources: &'a [(&'a str, &'a str)],
    pub request_target: &'a str,
    pub route_params: &'a BTreeMap<String, String>,
    pub loader_values: &'a BTreeMap<String, serde_json::Value>,
    pub form_result: Option<&'a form_result::AxFormResult>,
}

impl AxCompiledPageRender<'_> {
    pub fn render_document(
        self,
        translator: Option<translation::AxTranslator<'_>>,
    ) -> Result<String, PreviewError> {
        render_compiled_document(self, translator, true)
    }

    pub fn render_fragment(
        self,
        translator: Option<translation::AxTranslator<'_>>,
    ) -> Result<String, PreviewError> {
        render_compiled_document(self, translator, false)
    }
}

fn render_compiled_document(
    inputs: AxCompiledPageRender<'_>,
    translator: Option<translation::AxTranslator<'_>>,
    full_document: bool,
) -> Result<String, PreviewError> {
    let AxCompiledPageRender {
        document_json,
        import_sources,
        request_target,
        route_params,
        loader_values,
        form_result,
    } = inputs;
    let document = serde_json::from_str::<AxDocument>(document_json).map_err(|error| {
        PreviewError::Runtime {
            message: format!("failed to decode compiled page AST: {error}"),
        }
    })?;
    let scope = build_preview_route_scope(
        request_target,
        route_params,
        &parse_preview_query_fields(request_target),
    );
    let resolver = |path: &[String], args: &[AxValue]| {
        if let Some(translator) = translator.filter(|_| path == ["t"]) {
            return translate_page_call(translator, args);
        }
        if path == ["action"] {
            if let [AxValue::String(name)] = args {
                let route = request_target.split('?').next().unwrap_or("/");
                return Some(AxValue::String(format!(
                    "/__axonyx/action?path={}&name={}",
                    url_encode(route),
                    url_encode(name)
                )));
            }
        }
        let args = args.iter().map(preview_value_to_json).collect::<Vec<_>>();
        path.last()
            .map(|name| compiled_loader_call_key(name, &args))
            .and_then(|key| loader_values.get(&key))
            .cloned()
            .map(preview_json_to_value)
    };
    let import_resolver = |source: &str| {
        import_sources
            .iter()
            .find_map(|(name, contents)| (*name == source).then(|| (*contents).to_string()))
    };
    let (mut node, head) = if full_document {
        let (node, head) = lower_document_with_head(&document, scope, &resolver, &import_resolver)?;
        (node, Some(head))
    } else {
        let node =
            lower_document_with_scope_and_imports(&document, scope, &resolver, &import_resolver)?;
        (node, None)
    };
    if let Some(result) = form_result {
        result.apply_to_node(&mut node);
    }
    if let Some(head) = head {
        return Ok(render_document_with_locale(
            &head,
            &node,
            translator.map(|t| t.locale()),
        ));
    }
    let mut html = String::new();
    render_node(&node, &mut html);
    Ok(html)
}

fn translate_page_call(
    translator: translation::AxTranslator<'_>,
    args: &[AxValue],
) -> Option<AxValue> {
    let (key, translator) = match args {
        [AxValue::String(key)] => (key, translator),
        [AxValue::String(key), AxValue::String(locale)] => (key, translator.for_locale(locale)),
        _ => return None,
    };
    translator
        .translate(key)
        .map(|text| AxValue::String(text.into()))
}

pub fn compiled_loader_call_key(name: &str, args: &[serde_json::Value]) -> String {
    let encoded = serde_json::to_string(args).unwrap_or_else(|_| "[]".to_string());
    format!("{name}:{encoded}")
}

pub fn preview_ax_page_stream_response(
    ax_source: &str,
) -> Result<server::AxHttpResponse, PreviewError> {
    let document = parse_ax_auto(ax_source)?;
    let resolver = |_: &[String], _: &[AxValue]| None;
    let import_resolver = |_: &str| None;
    let (node, head) =
        lower_document_with_head(&document, BTreeMap::new(), &resolver, &import_resolver)?;

    Ok(render_preview_document_response(&head, &node))
}

pub fn ax_page_route_definition(
    method: impl Into<String>,
    path: impl Into<String>,
    page_source: &str,
) -> Result<server::AxRouteDefinition, PreviewError> {
    Ok(server::AxRouteDefinition::new_response(
        method,
        path,
        preview_ax_page_stream_response(page_source)?,
    ))
}

// Compatibility facade keeps route sources explicit; grouping them would break the public API.
#[allow(clippy::too_many_arguments)]
pub fn ax_page_route_definition_with_backend(
    method: impl Into<String>,
    path: impl Into<String>,
    layout_sources: &[&str],
    loader_sources: &[&str],
    action_sources: &[&str],
    page_source: &str,
    request_target: &str,
    store: &AxPreviewStore,
) -> Result<server::AxRouteDefinition, PreviewError> {
    Ok(server::AxRouteDefinition::new_response(
        method,
        path,
        preview_ax_route_stream_response_with_backend(
            layout_sources,
            loader_sources,
            action_sources,
            page_source,
            request_target,
            store,
        )?,
    ))
}

pub fn preview_ax_page_with_imports(
    ax_source: &str,
    import_resolver: &impl AxImportResolver,
) -> Result<String, PreviewError> {
    preview_ax_app_with_imports(None, ax_source, import_resolver)
}

pub fn preview_ax_app(
    layout_source: Option<&str>,
    page_source: &str,
) -> Result<String, PreviewError> {
    let layout_sources = layout_source.into_iter().collect::<Vec<_>>();
    preview_ax_route(&layout_sources, page_source)
}

pub fn preview_ax_app_with_imports(
    layout_source: Option<&str>,
    page_source: &str,
    import_resolver: &impl AxImportResolver,
) -> Result<String, PreviewError> {
    let layout_sources = layout_source.into_iter().collect::<Vec<_>>();
    preview_ax_route_with_imports(&layout_sources, page_source, import_resolver)
}

pub fn preview_ax_route(
    layout_sources: &[&str],
    page_source: &str,
) -> Result<String, PreviewError> {
    preview_ax_route_with_loaders(layout_sources, &[], page_source)
}

pub fn preview_ax_route_with_imports(
    layout_sources: &[&str],
    page_source: &str,
    import_resolver: &impl AxImportResolver,
) -> Result<String, PreviewError> {
    let response = preview_ax_route_stream_response_with_imports(
        layout_sources,
        page_source,
        import_resolver,
    )?;
    Ok(String::from_utf8(response.body.into_bytes())
        .expect("preview renderer only emits UTF-8 HTML"))
}

pub fn preview_ax_route_stream_response_with_imports(
    layout_sources: &[&str],
    page_source: &str,
    import_resolver: &impl AxImportResolver,
) -> Result<server::AxHttpResponse, PreviewError> {
    let store = AxPreviewStore::default();
    preview_ax_route_stream_response_with_backend_and_imports(
        layout_sources,
        &[],
        &[],
        page_source,
        "/",
        &store,
        import_resolver,
    )
}

pub fn preview_ax_route_with_loaders(
    layout_sources: &[&str],
    loader_sources: &[&str],
    page_source: &str,
) -> Result<String, PreviewError> {
    let store = AxPreviewStore::default();
    let response = preview_ax_route_stream_response_with_backend(
        layout_sources,
        loader_sources,
        &[],
        page_source,
        "/",
        &store,
    )?;
    Ok(String::from_utf8(response.body.into_bytes())
        .expect("preview renderer only emits UTF-8 HTML"))
}

pub fn preview_ax_route_stream_response(
    layout_sources: &[&str],
    page_source: &str,
) -> Result<server::AxHttpResponse, PreviewError> {
    preview_ax_route_stream_response_with_loaders(layout_sources, &[], page_source)
}

pub fn preview_ax_route_stream_response_with_loaders(
    layout_sources: &[&str],
    loader_sources: &[&str],
    page_source: &str,
) -> Result<server::AxHttpResponse, PreviewError> {
    let store = AxPreviewStore::default();
    preview_ax_route_stream_response_with_backend(
        layout_sources,
        loader_sources,
        &[],
        page_source,
        "/",
        &store,
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxPreviewStore {
    collections: BTreeMap<String, Vec<AxValue>>,
    throttles: BTreeMap<String, AxPreviewThrottle>,
}

#[derive(Debug, Clone)]
struct AxPreviewThrottle(std::sync::Arc<login_throttle::AxLoginThrottle>);

impl PartialEq for AxPreviewThrottle {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for AxPreviewThrottle {}

impl Default for AxPreviewStore {
    fn default() -> Self {
        let mut collections = BTreeMap::new();
        collections.insert(
            "posts".to_string(),
            sample_preview_collection_items("posts"),
        );
        collections.insert(
            "users".to_string(),
            sample_preview_collection_items("users"),
        );
        Self {
            collections,
            throttles: BTreeMap::new(),
        }
    }
}

impl AxPreviewStore {
    pub fn with_collection(mut self, collection: impl Into<String>, items: Vec<AxValue>) -> Self {
        self.collections.insert(collection.into(), items);
        self
    }

    pub fn collection_items(&self, collection: &str) -> Vec<AxValue> {
        self.collections
            .get(collection)
            .cloned()
            .unwrap_or_else(|| sample_preview_collection_items(collection))
    }

    fn ensure_collection(&mut self, collection: &str) -> &mut Vec<AxValue> {
        if !self.collections.contains_key(collection) {
            self.collections.insert(
                collection.to_string(),
                sample_preview_collection_items(collection),
            );
        }

        self.collections
            .get_mut(collection)
            .expect("collection should exist after ensure")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxPreviewActionResult {
    pub redirect_to: Option<String>,
    pub redirect_fallback: bool,
    pub value: AxValue,
    pub patches: Vec<AxPreviewStatePatch>,
    pub invalidations: Vec<AxPreviewInvalidation>,
    pub cookies: Vec<server::AxCookie>,
    pub error: Option<AxPreviewActionError>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxPreviewInvalidation {
    pub target: String,
    pub query_key: Vec<String>,
}

impl AxPreviewInvalidation {
    pub fn new(target: impl Into<String>) -> Self {
        let target = target.into();
        Self {
            query_key: vec![normalize_preview_invalidation_target(&target)],
            target,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxPreviewActionError {
    pub message: String,
    pub status: u16,
    pub value: AxValue,
}

impl AxPreviewActionError {
    pub fn validation(message: impl Into<String>, value: AxValue) -> Self {
        Self {
            message: message.into(),
            status: 422,
            value,
        }
    }

    pub fn forbidden() -> Self {
        Self {
            message: "forbidden".to_string(),
            status: 403,
            value: AxValue::record([("error", AxValue::String("forbidden".to_string()))]),
        }
    }
}

fn normalize_preview_invalidation_target(target: &str) -> String {
    let target = target.trim().trim_matches('"').trim_matches('/');
    if target.is_empty() {
        "root".to_string()
    } else {
        target.replace('/', ".")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxPreviewStatePatch {
    pub op: String,
    pub signal: String,
    pub value: AxValue,
    pub source: Option<String>,
}

impl AxPreviewStatePatch {
    pub fn set(signal: impl Into<String>, value: AxValue) -> Self {
        Self {
            op: "set".to_string(),
            signal: signal.into(),
            value,
            source: Some("action".to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxPreviewHttpResponse {
    pub status: u16,
    pub content_type: String,
    pub headers: BTreeMap<String, String>,
    pub set_cookies: Vec<String>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PreviewHandlers {
    routes: Vec<AxHandlerPlan>,
    loaders: BTreeMap<String, AxHandlerPlan>,
    actions: BTreeMap<String, AxHandlerPlan>,
    functions: BTreeMap<String, AxFunctionPlan>,
    type_context: AxDataContext,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PreviewFilter {
    field: String,
    op: AxQueryFilterOpPlan,
    value: AxValue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PreviewRouteMatch<'a> {
    handler: &'a AxHandlerPlan,
    params: BTreeMap<String, AxValue>,
}

struct PreviewBackendContext<'a> {
    env: &'a backend::AxEnv,
    runtime: Option<&'a dyn backend::AxBackendRuntime>,
}

struct PreviewActionContext<'a> {
    loaders: &'a BTreeMap<String, AxHandlerPlan>,
    type_context: &'a AxDataContext,
    env: &'a backend::AxEnv,
    runtime: Option<&'a dyn backend::AxBackendRuntime>,
    request: Option<&'a server::AxHttpRequest>,
    storage: Option<&'a dyn server::AxFileStorage>,
}

struct PreviewResponseValidation<'a> {
    enabled: bool,
    type_context: &'a AxDataContext,
}

pub fn preview_ax_route_with_backend(
    layout_sources: &[&str],
    loader_sources: &[&str],
    action_sources: &[&str],
    page_source: &str,
    request_target: &str,
    store: &AxPreviewStore,
) -> Result<String, PreviewError> {
    let import_resolver = |_: &str| None;
    let response = preview_ax_route_stream_response_with_backend_and_imports(
        layout_sources,
        loader_sources,
        action_sources,
        page_source,
        request_target,
        store,
        &import_resolver,
    )?;
    Ok(String::from_utf8(response.body.into_bytes())
        .expect("preview renderer only emits UTF-8 HTML"))
}

pub fn preview_ax_route_with_backend_and_imports(
    layout_sources: &[&str],
    loader_sources: &[&str],
    action_sources: &[&str],
    page_source: &str,
    request_target: &str,
    store: &AxPreviewStore,
    import_resolver: &impl AxImportResolver,
) -> Result<String, PreviewError> {
    let response = preview_ax_route_stream_response_with_backend_and_imports(
        layout_sources,
        loader_sources,
        action_sources,
        page_source,
        request_target,
        store,
        import_resolver,
    )?;
    Ok(String::from_utf8(response.body.into_bytes())
        .expect("preview renderer only emits UTF-8 HTML"))
}

pub fn preview_ax_route_stream_response_with_backend(
    layout_sources: &[&str],
    loader_sources: &[&str],
    action_sources: &[&str],
    page_source: &str,
    request_target: &str,
    store: &AxPreviewStore,
) -> Result<server::AxHttpResponse, PreviewError> {
    let import_resolver = |_: &str| None;
    preview_ax_route_stream_response_with_backend_and_imports(
        layout_sources,
        loader_sources,
        action_sources,
        page_source,
        request_target,
        store,
        &import_resolver,
    )
}

pub fn preview_ax_route_stream_response_with_backend_and_imports(
    layout_sources: &[&str],
    loader_sources: &[&str],
    action_sources: &[&str],
    page_source: &str,
    request_target: &str,
    store: &AxPreviewStore,
    import_resolver: &impl AxImportResolver,
) -> Result<server::AxHttpResponse, PreviewError> {
    let page_document = parse_ax_auto(page_source)?;
    let mut document = page_document;

    for (index, layout_source) in layout_sources.iter().enumerate().rev() {
        let layout_document = parse_ax_auto(layout_source)?;
        document = compose_layout_with_page(layout_document, document, index + 1);
    }

    let handlers = collect_preview_handlers(loader_sources, action_sources, &[])?;
    let cache = RefCell::new(BTreeMap::new());
    let env = backend::AxEnv::from_env();
    let route_scope = build_preview_route_scope(
        request_target,
        &BTreeMap::new(),
        &parse_preview_query_fields(request_target),
    );
    let resolve_context = PreviewResolveContext {
        handlers: &handlers,
        cache: &cache,
        env: &env,
        runtime: None,
        request_target,
        route_scope: &route_scope,
        store,
    };
    let resolver_error = RefCell::new(None);
    let resolver = |path: &[String], args: &[AxValue]| -> Option<AxValue> {
        match preview_resolve_call(&resolve_context, path, args) {
            Ok(value) => value,
            Err(error) => {
                let mut slot = resolver_error.borrow_mut();
                if slot.is_none() {
                    *slot = Some(error);
                }
                None
            }
        }
    };

    let (node, head) = match lower_document_with_head(
        &document,
        route_scope.clone(),
        &resolver,
        import_resolver,
    ) {
        Ok(node) => node,
        Err(error) => {
            if let Some(runtime_error) = resolver_error.into_inner() {
                return Err(runtime_error);
            }
            return Err(error.into());
        }
    };

    if let Some(runtime_error) = resolver_error.into_inner() {
        return Err(runtime_error);
    }

    Ok(render_preview_document_response(&head, &node))
}

pub fn preview_ax_route_with_request_context(
    layout_sources: &[&str],
    loader_sources: &[&str],
    action_sources: &[&str],
    page_source: &str,
    request_target: &str,
    route_params: &BTreeMap<String, String>,
    store: &AxPreviewStore,
) -> Result<String, PreviewError> {
    let import_resolver = |_: &str| None;
    preview_ax_route_with_request_context_and_imports(
        layout_sources,
        loader_sources,
        action_sources,
        page_source,
        request_target,
        route_params,
        store,
        &import_resolver,
    )
}

// Compatibility facade mirrors the generated route inputs without an opaque options bag.
#[allow(clippy::too_many_arguments)]
pub fn preview_ax_route_with_request_context_and_imports(
    layout_sources: &[&str],
    loader_sources: &[&str],
    action_sources: &[&str],
    page_source: &str,
    request_target: &str,
    route_params: &BTreeMap<String, String>,
    store: &AxPreviewStore,
    import_resolver: &impl AxImportResolver,
) -> Result<String, PreviewError> {
    preview_ax_route_with_request_context_runtime_and_imports(
        layout_sources,
        loader_sources,
        action_sources,
        page_source,
        request_target,
        route_params,
        None,
        None,
        None,
        store,
        import_resolver,
    )
}

// Compatibility facade mirrors the generated route inputs without an opaque options bag.
#[allow(clippy::too_many_arguments)]
pub fn preview_ax_route_with_request_context_and_runtime_and_imports(
    layout_sources: &[&str],
    loader_sources: &[&str],
    action_sources: &[&str],
    page_source: &str,
    request_target: &str,
    route_params: &BTreeMap<String, String>,
    runtime: &dyn backend::AxBackendRuntime,
    store: &AxPreviewStore,
    import_resolver: &impl AxImportResolver,
) -> Result<String, PreviewError> {
    preview_ax_route_with_request_context_runtime_and_imports(
        layout_sources,
        loader_sources,
        action_sources,
        page_source,
        request_target,
        route_params,
        Some(runtime),
        None,
        None,
        store,
        import_resolver,
    )
}

/// Render using only the server-owned HTTP request for authentication.
#[allow(clippy::too_many_arguments)]
pub fn preview_ax_route_with_http_request_and_runtime_and_imports(
    layout_sources: &[&str],
    loader_sources: &[&str],
    action_sources: &[&str],
    page_source: &str,
    request: &server::AxHttpRequest,
    route_params: &BTreeMap<String, String>,
    runtime: &dyn backend::AxBackendRuntime,
    store: &AxPreviewStore,
    import_resolver: &impl AxImportResolver,
) -> Result<String, PreviewError> {
    preview_ax_route_with_request_context_runtime_and_imports(
        layout_sources,
        loader_sources,
        action_sources,
        page_source,
        &request.target,
        route_params,
        Some(runtime),
        Some(request),
        None,
        store,
        import_resolver,
    )
}

/// Render request-local validation metadata into the tree, before serialization.
#[allow(clippy::too_many_arguments)]
pub fn preview_ax_route_with_form_result_and_imports(
    layout_sources: &[&str],
    loader_sources: &[&str],
    action_sources: &[&str],
    page_source: &str,
    request: &server::AxHttpRequest,
    route_params: &BTreeMap<String, String>,
    runtime: Option<&dyn backend::AxBackendRuntime>,
    form: &form_result::AxFormResult,
    store: &AxPreviewStore,
    import_resolver: &impl AxImportResolver,
) -> Result<String, PreviewError> {
    preview_ax_route_with_request_context_runtime_and_imports(
        layout_sources,
        loader_sources,
        action_sources,
        page_source,
        &request.target,
        route_params,
        runtime,
        Some(request),
        Some(form),
        store,
        import_resolver,
    )
}

// Internal counterpart intentionally matches the public compatibility facade above.
#[allow(clippy::too_many_arguments)]
fn preview_ax_route_with_request_context_runtime_and_imports(
    layout_sources: &[&str],
    loader_sources: &[&str],
    action_sources: &[&str],
    page_source: &str,
    request_target: &str,
    route_params: &BTreeMap<String, String>,
    runtime: Option<&dyn backend::AxBackendRuntime>,
    request: Option<&server::AxHttpRequest>,
    form: Option<&form_result::AxFormResult>,
    store: &AxPreviewStore,
    import_resolver: &impl AxImportResolver,
) -> Result<String, PreviewError> {
    render_preview_route(
        AxPreviewRouteRender {
            layout_sources,
            loader_sources,
            action_sources,
            page_source,
            request_target,
            route_params,
            runtime,
            request,
            form,
        },
        store,
        import_resolver,
        None,
    )
}

/// Inputs for one source-backed preview render, including optional server context.
pub struct AxPreviewRouteRender<'a> {
    pub layout_sources: &'a [&'a str],
    pub loader_sources: &'a [&'a str],
    pub action_sources: &'a [&'a str],
    pub page_source: &'a str,
    pub request_target: &'a str,
    pub route_params: &'a BTreeMap<String, String>,
    pub runtime: Option<&'a dyn backend::AxBackendRuntime>,
    pub request: Option<&'a server::AxHttpRequest>,
    pub form: Option<&'a form_result::AxFormResult>,
}

/// Render a preview with an optional translator selected for this request.
pub fn render_preview_route(
    inputs: AxPreviewRouteRender<'_>,
    store: &AxPreviewStore,
    import_resolver: &impl AxImportResolver,
    translator: Option<translation::AxTranslator<'_>>,
) -> Result<String, PreviewError> {
    let AxPreviewRouteRender {
        layout_sources,
        loader_sources,
        action_sources,
        page_source,
        request_target,
        route_params,
        runtime,
        request,
        form,
    } = inputs;
    let document = compose_page_document(layout_sources, page_source, translator.is_some())?;

    let handlers = collect_preview_handlers(loader_sources, action_sources, &[])?;
    let cache = RefCell::new(BTreeMap::new());
    let fallback_env;
    let env = if let Some(runtime) = runtime {
        runtime.env()
    } else {
        fallback_env = backend::AxEnv::from_env();
        &fallback_env
    };
    let route_scope = build_preview_route_scope(
        request_target,
        route_params,
        &parse_preview_query_fields(request_target),
    );
    let mut loader_scope = route_scope.clone();
    if let Some(request) = request {
        let session = if handlers
            .loaders
            .values()
            .any(|loader| loader.steps.iter().any(ax_step_uses_auth_subject))
        {
            runtime
                .ok_or_else(|| PreviewError::Runtime {
                    message: "Auth.subject requires a configured backend runtime".to_string(),
                })?
                .load_session(request)?
        } else {
            None
        };
        loader_scope.insert(
            "Auth".to_string(),
            build_preview_auth_record(request, env, session.as_ref()),
        );
    }
    let resolve_context = PreviewResolveContext {
        handlers: &handlers,
        cache: &cache,
        env,
        runtime,
        request_target,
        route_scope: &loader_scope,
        store,
    };
    let resolver_error = RefCell::new(None);
    let resolver = |path: &[String], args: &[AxValue]| -> Option<AxValue> {
        if let Some(translator) = translator.filter(|_| path == ["t"]) {
            return translate_page_call(translator, args);
        }
        match preview_resolve_call(&resolve_context, path, args) {
            Ok(value) => value,
            Err(error) => {
                let mut slot = resolver_error.borrow_mut();
                if slot.is_none() {
                    *slot = Some(error);
                }
                None
            }
        }
    };

    let (mut node, head) = match lower_document_with_head(
        &document,
        route_scope.clone(),
        &resolver,
        import_resolver,
    ) {
        Ok(node) => node,
        Err(error) => {
            if let Some(runtime_error) = resolver_error.into_inner() {
                return Err(runtime_error);
            }
            return Err(error.into());
        }
    };

    if let Some(runtime_error) = resolver_error.into_inner() {
        return Err(runtime_error);
    }

    if let Some(form) = form {
        form.apply_to_node(&mut node);
    }
    Ok(render_document_with_locale(
        &head,
        &node,
        translator.map(|t| t.locale()),
    ))
}

pub fn execute_preview_action_sources(
    action_sources: &[&str],
    action_name: &str,
    input_fields: &BTreeMap<String, String>,
    store: &mut AxPreviewStore,
) -> Result<AxPreviewActionResult, PreviewError> {
    let handlers = collect_preview_handlers(&[], action_sources, &[])?;
    let env = backend::AxEnv::from_env();
    execute_preview_action(
        &handlers.actions,
        &handlers.functions,
        action_name,
        input_fields,
        PreviewActionContext {
            loaders: &handlers.loaders,
            type_context: &handlers.type_context,
            env: &env,
            runtime: None,
            request: None,
            storage: None,
        },
        store,
    )
}

pub fn execute_preview_action_sources_with_runtime(
    action_sources: &[&str],
    action_name: &str,
    input_fields: &BTreeMap<String, String>,
    runtime: &dyn backend::AxBackendRuntime,
    store: &mut AxPreviewStore,
) -> Result<AxPreviewActionResult, PreviewError> {
    let handlers = collect_preview_handlers(&[], action_sources, &[])?;
    execute_preview_action(
        &handlers.actions,
        &handlers.functions,
        action_name,
        input_fields,
        PreviewActionContext {
            loaders: &handlers.loaders,
            type_context: &handlers.type_context,
            env: runtime.env(),
            runtime: Some(runtime),
            request: None,
            storage: None,
        },
        store,
    )
}

pub fn execute_preview_action_request_sources_with_storage(
    action_sources: &[&str],
    action_name: &str,
    request: &server::AxHttpRequest,
    storage: &dyn server::AxFileStorage,
    store: &mut AxPreviewStore,
) -> Result<AxPreviewActionResult, PreviewError> {
    let handlers = collect_preview_handlers(&[], action_sources, &[])?;
    let env = backend::AxEnv::from_env();
    execute_preview_action(
        &handlers.actions,
        &handlers.functions,
        action_name,
        &BTreeMap::new(),
        PreviewActionContext {
            loaders: &handlers.loaders,
            type_context: &handlers.type_context,
            env: &env,
            runtime: None,
            request: Some(request),
            storage: Some(storage),
        },
        store,
    )
}

pub fn execute_preview_action_request_sources_with_runtime_and_storage(
    action_sources: &[&str],
    action_name: &str,
    request: &server::AxHttpRequest,
    runtime: &dyn backend::AxBackendRuntime,
    storage: &dyn server::AxFileStorage,
    store: &mut AxPreviewStore,
) -> Result<AxPreviewActionResult, PreviewError> {
    let handlers = collect_preview_handlers(&[], action_sources, &[])?;
    execute_preview_action(
        &handlers.actions,
        &handlers.functions,
        action_name,
        &BTreeMap::new(),
        PreviewActionContext {
            loaders: &handlers.loaders,
            type_context: &handlers.type_context,
            env: runtime.env(),
            runtime: Some(runtime),
            request: Some(request),
            storage: Some(storage),
        },
        store,
    )
}

pub fn execute_preview_route_sources(
    route_sources: &[&str],
    method: &str,
    request_target: &str,
    store: &mut AxPreviewStore,
) -> Result<Option<AxPreviewHttpResponse>, PreviewError> {
    let request = server::AxHttpRequest::new(method, request_target);
    execute_preview_route_request_sources(route_sources, &request, store)
}

pub fn execute_preview_route_request_sources(
    route_sources: &[&str],
    request: &server::AxHttpRequest,
    store: &mut AxPreviewStore,
) -> Result<Option<AxPreviewHttpResponse>, PreviewError> {
    execute_preview_route_request_sources_validated(route_sources, request, false, store)
}

pub fn execute_preview_route_request_sources_validated(
    route_sources: &[&str],
    request: &server::AxHttpRequest,
    validate_response: bool,
    store: &mut AxPreviewStore,
) -> Result<Option<AxPreviewHttpResponse>, PreviewError> {
    let handlers = collect_preview_handlers(&[], &[], route_sources)?;
    let env = backend::AxEnv::from_env();
    let request_path = normalize_preview_request_path(&request.target)?;
    let query = parse_preview_query_fields(&request.target);
    execute_preview_route(
        &handlers,
        request,
        &request_path,
        &query,
        PreviewBackendContext {
            env: &env,
            runtime: None,
        },
        PreviewResponseValidation {
            enabled: validate_response,
            type_context: &handlers.type_context,
        },
        store,
    )
}

pub fn execute_preview_route_request_sources_with_runtime(
    route_sources: &[&str],
    request: &server::AxHttpRequest,
    runtime: &dyn backend::AxBackendRuntime,
    store: &mut AxPreviewStore,
) -> Result<Option<AxPreviewHttpResponse>, PreviewError> {
    execute_preview_route_request_sources_with_runtime_validated(
        route_sources,
        request,
        runtime,
        false,
        store,
    )
}

pub fn execute_preview_route_request_sources_with_runtime_validated(
    route_sources: &[&str],
    request: &server::AxHttpRequest,
    runtime: &dyn backend::AxBackendRuntime,
    validate_response: bool,
    store: &mut AxPreviewStore,
) -> Result<Option<AxPreviewHttpResponse>, PreviewError> {
    let handlers = collect_preview_handlers(&[], &[], route_sources)?;
    let env = runtime.env();
    let request_path = normalize_preview_request_path(&request.target)?;
    let query = parse_preview_query_fields(&request.target);
    execute_preview_route(
        &handlers,
        request,
        &request_path,
        &query,
        PreviewBackendContext {
            env,
            runtime: Some(runtime),
        },
        PreviewResponseValidation {
            enabled: validate_response,
            type_context: &handlers.type_context,
        },
        store,
    )
}

pub fn preview_action_endpoint_path(request_path: &str, action_name: &str) -> String {
    format!(
        "/__axonyx/action?path={}&name={}",
        url_encode(request_path),
        url_encode(action_name)
    )
}

fn collect_preview_handlers(
    loader_sources: &[&str],
    action_sources: &[&str],
    route_sources: &[&str],
) -> Result<PreviewHandlers, PreviewError> {
    let mut routes = Vec::new();
    let mut loaders = BTreeMap::new();
    let mut actions = BTreeMap::new();
    let mut functions = BTreeMap::new();
    let mut globals = Vec::new();
    let mut type_context = AxDataContext::new();

    for source in route_sources {
        let document = parse_backend_ax(source)?;
        let plan = lower_backend_document(&document)?;
        collect_preview_types(&plan, &mut type_context);
        globals.extend(plan.globals);
        collect_preview_functions(plan.functions, &mut functions);

        for handler in plan.handlers {
            match &handler.kind {
                AxHandlerKind::Route { .. } => routes.push(handler),
                AxHandlerKind::Loader { .. } => {
                    loaders.insert(handler.name.clone(), handler);
                }
                AxHandlerKind::Action { .. } | AxHandlerKind::Job => {}
            }
        }
    }

    for source in loader_sources {
        let document = parse_backend_ax(source)?;
        let plan = lower_backend_document(&document)?;
        collect_preview_types(&plan, &mut type_context);
        globals.extend(plan.globals);
        collect_preview_functions(plan.functions, &mut functions);

        for handler in plan.handlers {
            if matches!(handler.kind, AxHandlerKind::Loader { .. }) {
                loaders.insert(handler.name.clone(), handler);
            }
        }
    }

    for source in action_sources {
        let document = parse_backend_ax(source)?;
        let plan = lower_backend_document(&document)?;
        collect_preview_types(&plan, &mut type_context);
        globals.extend(plan.globals);
        collect_preview_functions(plan.functions, &mut functions);

        for handler in plan.handlers {
            match handler.kind {
                AxHandlerKind::Action { .. } => {
                    actions.insert(handler.name.clone(), handler);
                }
                AxHandlerKind::Loader { .. } => {
                    loaders.insert(handler.name.clone(), handler);
                }
                AxHandlerKind::Route { .. } | AxHandlerKind::Job => {}
            }
        }
    }

    routes = routes
        .into_iter()
        .map(|handler| with_preview_globals(handler, &globals))
        .collect();
    loaders = loaders
        .into_iter()
        .map(|(name, handler)| (name, with_preview_globals(handler, &globals)))
        .collect();
    actions = actions
        .into_iter()
        .map(|(name, handler)| (name, with_preview_globals(handler, &globals)))
        .collect();

    Ok(PreviewHandlers {
        routes,
        loaders,
        actions,
        functions,
        type_context,
    })
}

fn collect_preview_types(
    plan: &axonyx_core::ax_backend_lowering_prelude::AxBackendPlan,
    context: &mut AxDataContext,
) {
    for literal_union in &plan.literal_unions {
        context
            .literal_unions
            .insert(literal_union.name.clone(), literal_union.literals.clone());
    }
    for record in &plan.types {
        context.records.insert(
            record.name.clone(),
            record
                .fields
                .iter()
                .fold(AxRecordType::new(&record.name), |record, field| {
                    record.field(&field.name, field.ty.clone())
                }),
        );
    }
}

fn collect_preview_functions(
    functions: impl IntoIterator<Item = AxFunctionPlan>,
    out: &mut BTreeMap<String, AxFunctionPlan>,
) {
    for function in functions {
        out.insert(function.name.clone(), function);
    }
}

struct PreviewResolveContext<'a> {
    handlers: &'a PreviewHandlers,
    cache: &'a RefCell<BTreeMap<String, AxValue>>,
    env: &'a backend::AxEnv,
    runtime: Option<&'a dyn backend::AxBackendRuntime>,
    request_target: &'a str,
    route_scope: &'a BTreeMap<String, AxValue>,
    store: &'a AxPreviewStore,
}

fn preview_resolve_call(
    context: &PreviewResolveContext<'_>,
    path: &[String],
    args: &[AxValue],
) -> Result<Option<AxValue>, PreviewError> {
    let PreviewResolveContext {
        handlers,
        cache,
        env,
        runtime,
        request_target,
        route_scope,
        store,
    } = context;
    let runtime = *runtime;
    if path == ["load".to_string()] {
        let [AxValue::String(loader_name)] = args else {
            return Err(PreviewError::Runtime {
                message: "load(...) expects a single loader name".to_string(),
            });
        };

        let cache_key = preview_loader_cache_key(loader_name, &[]);
        if let Some(cached) = cache.borrow().get(&cache_key).cloned() {
            return Ok(Some(cached));
        }

        let loader = handlers
            .loaders
            .get(loader_name)
            .ok_or_else(|| PreviewError::Runtime {
                message: format!("loader `{loader_name}` was not found for this route"),
            })?;
        let value = execute_preview_loader(
            loader,
            &[],
            route_scope,
            env,
            runtime,
            store,
            &handlers.functions,
        )?;
        cache.borrow_mut().insert(cache_key, value.clone());
        return Ok(Some(value));
    }

    if path.len() == 1 {
        let loader_name = &path[0];
        let cache_key = preview_loader_cache_key(loader_name, args);
        if let Some(cached) = cache.borrow().get(&cache_key).cloned() {
            return Ok(Some(cached));
        }

        if let Some(loader) = handlers.loaders.get(loader_name) {
            let value = execute_preview_loader(
                loader,
                args,
                route_scope,
                env,
                runtime,
                store,
                &handlers.functions,
            )?;
            cache.borrow_mut().insert(cache_key, value.clone());
            return Ok(Some(value));
        }

        if let Some(function) = handlers.functions.get(loader_name) {
            let value =
                execute_preview_function(function, args, route_scope, env, &handlers.functions)?;
            cache.borrow_mut().insert(cache_key, value.clone());
            return Ok(Some(value));
        }
    }

    if path == ["action".to_string()] {
        let [AxValue::String(action_name)] = args else {
            return Err(PreviewError::Runtime {
                message: "action(...) expects a single action name".to_string(),
            });
        };

        if !handlers.actions.contains_key(action_name) {
            return Err(PreviewError::Runtime {
                message: format!("action `{action_name}` was not found for this route"),
            });
        }

        return Ok(Some(AxValue::String(preview_action_endpoint_path(
            request_target,
            action_name,
        ))));
    }

    if path.len() == 3 && path[0] == "db" && path[2] == "all" {
        if !args.is_empty() {
            return Err(PreviewError::Runtime {
                message: "db.<collection>.all() does not accept arguments".to_string(),
            });
        }

        return Ok(Some(AxValue::List(store.collection_items(&path[1]))));
    }

    if path == ["Content".to_string(), "Collection".to_string()] {
        let [AxValue::String(collection)] = args else {
            return Err(PreviewError::Runtime {
                message: "Content.Collection(...) expects a collection name".to_string(),
            });
        };

        return Ok(Some(AxValue::List(store.collection_items(collection))));
    }

    Ok(None)
}

fn preview_loader_cache_key(loader_name: &str, args: &[AxValue]) -> String {
    if args.is_empty() {
        return loader_name.to_string();
    }

    let args = args
        .iter()
        .map(preview_value_cache_key)
        .collect::<Vec<_>>()
        .join(",");
    format!("{loader_name}({args})")
}

fn preview_value_cache_key(value: &AxValue) -> String {
    match value {
        AxValue::Null => "null".to_string(),
        AxValue::String(value) => format!("s:{value:?}"),
        AxValue::Number(value) => format!("n:{value}"),
        AxValue::Float(value) => format!("f:{:?}", value.get()),
        AxValue::Bool(value) => format!("b:{value}"),
        AxValue::Record(fields) => {
            let fields = fields
                .iter()
                .map(|(key, value)| format!("{key}:{}", preview_value_cache_key(value)))
                .collect::<Vec<_>>()
                .join(",");
            format!("r:{{{fields}}}")
        }
        AxValue::List(items) => {
            let items = items
                .iter()
                .map(preview_value_cache_key)
                .collect::<Vec<_>>()
                .join(",");
            format!("l:[{items}]")
        }
    }
}

fn execute_preview_loader(
    loader: &AxHandlerPlan,
    args: &[AxValue],
    initial_scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
    runtime: Option<&dyn backend::AxBackendRuntime>,
    store: &AxPreviewStore,
    functions: &BTreeMap<String, AxFunctionPlan>,
) -> Result<AxValue, PreviewError> {
    let mut scope = initial_scope.clone();
    // Request-free rendering must never invent an authenticated identity.
    scope
        .entry("Auth".to_string())
        .or_insert_with(|| AxValue::record([("subject", AxValue::Null)]));
    let AxHandlerKind::Loader { input, .. } = &loader.kind else {
        return Err(PreviewError::Runtime {
            message: format!("handler `{}` is not a loader", loader.name),
        });
    };
    if args.len() > input.len() {
        return Err(PreviewError::Runtime {
            message: format!(
                "loader `{}` expected {} argument(s) but received {}",
                loader.name,
                input.len(),
                args.len()
            ),
        });
    }
    if !input.is_empty() {
        scope.insert(
            "input".to_string(),
            build_preview_loader_input_record(input, args)?,
        );
    }

    for step in &loader.steps {
        match step {
            AxStepPlan::Let { binding, value } => {
                let value = eval_preview_value_with_functions(
                    value, &scope, env, runtime, store, functions,
                )?;
                scope.insert(binding.clone(), value);
            }
            AxStepPlan::Return(value) => {
                return eval_preview_return_with_functions(value, &scope, env, functions)
            }
            AxStepPlan::Require { value, fallback } => {
                let requirement =
                    eval_preview_require_expr_with_functions(value, &scope, env, functions)?;
                if !preview_require_passes(&requirement) {
                    return Err(match fallback {
                        Some(AxReturnPlan::Redirect { target, status }) => {
                            let location =
                                eval_preview_expr_with_functions(target, &scope, env, functions)?
                                    .as_string();
                            backend::AxRuntimeError::page_redirect(location, status.unwrap_or(302))
                                .into()
                        }
                        Some(AxReturnPlan::NotFound) => backend::AxRuntimeError::NotFound.into(),
                        Some(AxReturnPlan::Forbidden) => backend::AxRuntimeError::Forbidden.into(),
                        Some(AxReturnPlan::Expr(expr)) | Some(AxReturnPlan::Json(expr))
                            if expr.code.trim().starts_with("error(") =>
                        {
                            backend::AxRuntimeError::Unauthorized.into()
                        }
                        _ => PreviewError::Runtime {
                            message: "Loader requirement failed.".to_string(),
                        },
                    });
                }
            }
            AxStepPlan::Insert { .. }
            | AxStepPlan::Transaction { .. }
            | AxStepPlan::Update { .. }
            | AxStepPlan::Delete { .. }
            | AxStepPlan::Revalidate { .. }
            | AxStepPlan::Patch { .. }
            | AxStepPlan::Hook { .. }
            | AxStepPlan::Header { .. }
            | AxStepPlan::Cookie { .. }
            | AxStepPlan::ClearCookie { .. }
            | AxStepPlan::SessionCreate { .. }
            | AxStepPlan::SessionDestroy
            | AxStepPlan::SessionRefresh
            | AxStepPlan::Send { .. } => {}
        }
    }

    Ok(AxValue::Null)
}

fn execute_preview_function(
    function: &AxFunctionPlan,
    args: &[AxValue],
    initial_scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
    functions: &BTreeMap<String, AxFunctionPlan>,
) -> Result<AxValue, PreviewError> {
    if args.len() > function.input.len() {
        return Err(PreviewError::Runtime {
            message: format!(
                "function `{}` expected {} argument(s) but received {}",
                function.name,
                function.input.len(),
                args.len()
            ),
        });
    }

    let mut scope = initial_scope.clone();
    bind_preview_function_inputs(function, args, &mut scope)?;

    for step in &function.steps {
        match step {
            AxStepPlan::Let { binding, value } => match value {
                AxValuePlan::Expr(expr) => {
                    let value = eval_preview_expr_with_functions(expr, &scope, env, functions)?;
                    scope.insert(binding.clone(), value);
                }
                AxValuePlan::Call { path, args } => {
                    let value = eval_preview_expr_with_functions(
                        &preview_call_expr(path, args),
                        &scope,
                        env,
                        functions,
                    )?;
                    scope.insert(binding.clone(), value);
                }
                AxValuePlan::Query(_) => {
                    return Err(PreviewError::Runtime {
                        message: format!(
                            "function `{}` cannot use query-backed data binding `{}` in preview yet",
                            function.name, binding
                        ),
                    });
                }
                AxValuePlan::StorageSave { .. } => {
                    return Err(PreviewError::Runtime {
                        message: format!("function `{}` cannot call Storage.save", function.name),
                    });
                }
            },
            AxStepPlan::Return(value) => {
                return eval_preview_return_with_functions(value, &scope, env, functions)
            }
            AxStepPlan::Insert { .. }
            | AxStepPlan::Transaction { .. }
            | AxStepPlan::Update { .. }
            | AxStepPlan::Delete { .. }
            | AxStepPlan::Revalidate { .. }
            | AxStepPlan::Patch { .. }
            | AxStepPlan::Hook { .. }
            | AxStepPlan::Header { .. }
            | AxStepPlan::Cookie { .. }
            | AxStepPlan::ClearCookie { .. }
            | AxStepPlan::SessionCreate { .. }
            | AxStepPlan::SessionDestroy
            | AxStepPlan::SessionRefresh
            | AxStepPlan::Require { .. }
            | AxStepPlan::Send { .. } => {
                return Err(PreviewError::Runtime {
                    message: format!(
                        "function `{}` only supports data and return steps in preview",
                        function.name
                    ),
                });
            }
        }
    }

    Ok(AxValue::Null)
}

fn bind_preview_function_inputs(
    function: &AxFunctionPlan,
    args: &[AxValue],
    scope: &mut BTreeMap<String, AxValue>,
) -> Result<(), PreviewError> {
    for (index, field) in function.input.iter().enumerate() {
        let Some(value) = args.get(index).cloned() else {
            if let Some(default) = &field.default {
                scope.insert(
                    field.name.clone(),
                    coerce_preview_default_input_value(&field.name, &field.rust_ty, default)?,
                );
                continue;
            }
            if field.optional {
                scope.insert(field.name.clone(), AxValue::Null);
                continue;
            }
            return Err(PreviewError::Runtime {
                message: format!("missing required function input `{}`", field.name),
            });
        };
        scope.insert(
            field.name.clone(),
            coerce_preview_function_input_value(field, value)?,
        );
    }
    Ok(())
}

fn execute_preview_action(
    actions: &BTreeMap<String, AxHandlerPlan>,
    functions: &BTreeMap<String, AxFunctionPlan>,
    action_name: &str,
    input_fields: &BTreeMap<String, String>,
    context: PreviewActionContext<'_>,
    store: &mut AxPreviewStore,
) -> Result<AxPreviewActionResult, PreviewError> {
    let PreviewActionContext {
        loaders,
        type_context,
        env,
        runtime,
        request,
        storage,
    } = context;
    let action = actions
        .get(action_name)
        .ok_or_else(|| PreviewError::Runtime {
            message: format!("action `{action_name}` was not found for this route"),
        })?;

    let AxHandlerKind::Action { input, .. } = &action.kind else {
        return Err(PreviewError::Runtime {
            message: format!("handler `{action_name}` is not an action"),
        });
    };
    axonyx_core::ax_backend_codegen::validate_login_throttle_hooks(action).map_err(|_| {
        PreviewError::Runtime {
            message: "invalid Login.throttle hook".to_string(),
        }
    })?;

    let mut scope = BTreeMap::new();
    scope.insert(
        "input".to_string(),
        build_preview_input_record(input, input_fields, request, type_context)?,
    );
    if let Some(request) = request {
        let query_uses_auth = action.steps.iter().any(|step| {
            matches!(step, AxStepPlan::Let { value: AxValuePlan::Call { path, .. }, .. }
                if path.len() == 1 && loaders.get(&path[0]).is_some_and(|query|
                    query.steps.iter().any(ax_step_uses_auth_subject)))
        });
        let session = if query_uses_auth || action.steps.iter().any(ax_step_uses_auth_subject) {
            runtime
                .ok_or_else(|| PreviewError::Runtime {
                    message: "Auth.subject requires a configured backend runtime".to_string(),
                })?
                .load_session(request)?
        } else {
            None
        };
        scope.insert(
            "Auth".to_string(),
            build_preview_auth_record(request, env, session.as_ref()),
        );
    }

    let mut redirect_to = None;
    let mut redirect_fallback = true;
    let mut value = AxValue::record([("ok", AxValue::Bool(true))]);
    let mut patches = Vec::new();
    let mut invalidations = Vec::new();
    let mut cookies = Vec::new();

    for step in &action.steps {
        match step {
            AxStepPlan::Let {
                binding,
                value: plan,
            } => {
                let evaluated = match plan {
                    AxValuePlan::Call { path, args }
                        if path.len() == 1 && loaders.contains_key(&path[0]) =>
                    {
                        let request = request.ok_or_else(|| PreviewError::Runtime {
                            message: "action query calls require an HTTP request".to_string(),
                        })?;
                        let args = args
                            .iter()
                            .map(|arg| {
                                eval_preview_expr_with_functions(arg, &scope, env, functions)
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        // Do not expose action locals/input or manufacture page route parameters.
                        let query_scope = BTreeMap::from([
                            (
                                "Auth".to_string(),
                                scope.get("Auth").cloned().unwrap_or(AxValue::Null),
                            ),
                            ("params".to_string(), AxValue::Record(BTreeMap::new())),
                            (
                                "query".to_string(),
                                AxValue::Record(
                                    parse_preview_query_fields(&request.target)
                                        .into_iter()
                                        .map(|(key, value)| (key, AxValue::String(value)))
                                        .collect(),
                                ),
                            ),
                            ("request".to_string(), build_preview_request_record(request)),
                        ]);
                        execute_preview_loader(
                            &loaders[&path[0]],
                            &args,
                            &query_scope,
                            env,
                            runtime,
                            store,
                            functions,
                        )?
                    }
                    AxValuePlan::StorageSave { capability, input } => {
                        let request = request.ok_or_else(|| PreviewError::Runtime {
                            message: "Storage.save requires an HTTP action request".to_string(),
                        })?;
                        let storage = storage.ok_or_else(|| PreviewError::Runtime {
                            message: "Storage.save requires a configured storage runtime"
                                .to_string(),
                        })?;
                        let file =
                            request
                                .incoming_file(input)
                                .ok_or_else(|| PreviewError::Runtime {
                                    message: format!("missing required file input `{input}`"),
                                })?;
                        let file_ref = storage.save_file(capability, file)?;
                        let value = serde_json::to_value(file_ref).map_err(|error| {
                            PreviewError::Runtime {
                                message: format!("failed to serialize FileRef: {error}"),
                            }
                        })?;
                        preview_json_to_value(value)
                    }
                    _ => eval_preview_value_with_functions(
                        plan, &scope, env, runtime, store, functions,
                    )?,
                };
                scope.insert(binding.clone(), evaluated);
            }
            AxStepPlan::Insert { collection, fields } => {
                let mut record =
                    eval_preview_fields_with_functions(fields, &scope, env, functions)?;
                if let Some(runtime) = runtime {
                    runtime.insert(&backend::AxInsertRequest {
                        collection: collection.clone(),
                        fields: record
                            .into_iter()
                            .map(|(key, value)| (key, preview_value_to_json(&value)))
                            .collect(),
                    })?;
                } else {
                    assign_preview_id(&mut record, store.collection_items(collection).len());
                    store
                        .ensure_collection(collection)
                        .push(AxValue::Record(record));
                }
                push_preview_auto_invalidation(&mut invalidations, collection.clone());
            }
            AxStepPlan::Transaction { operations } => {
                execute_preview_transaction(operations, &scope, env, runtime, store, functions)?;
                for operation in operations {
                    push_preview_auto_invalidation(
                        &mut invalidations,
                        preview_transaction_collection(operation).to_string(),
                    );
                }
            }
            AxStepPlan::Update {
                collection,
                fields,
                filters,
            } => {
                let fields = eval_preview_fields_with_functions(fields, &scope, env, functions)?;
                let filters = eval_preview_filters_with_functions(filters, &scope, env, functions)?;
                if let Some(runtime) = runtime {
                    runtime.update(&backend::AxUpdateRequest {
                        collection: collection.clone(),
                        fields: fields
                            .into_iter()
                            .map(|(key, value)| (key, preview_value_to_json(&value)))
                            .collect(),
                        filters: filters
                            .into_iter()
                            .map(|filter| backend::AxQueryFilterRequest {
                                field: filter.field,
                                op: preview_filter_op_to_runtime(filter.op),
                                value: preview_value_to_json(&filter.value),
                            })
                            .collect(),
                    })?;
                } else {
                    for item in store.ensure_collection(collection).iter_mut() {
                        if preview_record_matches_all(item, &filters) {
                            apply_preview_fields(item, &fields);
                        }
                    }
                }
                push_preview_auto_invalidation(&mut invalidations, collection.clone());
            }
            AxStepPlan::Delete {
                collection,
                filters,
            } => {
                let filters = eval_preview_filters_with_functions(filters, &scope, env, functions)?;
                if let Some(runtime) = runtime {
                    runtime.delete(&backend::AxDeleteRequest {
                        collection: collection.clone(),
                        filters: filters
                            .into_iter()
                            .map(|filter| backend::AxQueryFilterRequest {
                                field: filter.field,
                                op: preview_filter_op_to_runtime(filter.op),
                                value: preview_value_to_json(&filter.value),
                            })
                            .collect(),
                    })?;
                } else {
                    store
                        .ensure_collection(collection)
                        .retain(|item| !preview_record_matches_all(item, &filters));
                }
                push_preview_auto_invalidation(&mut invalidations, collection.clone());
            }
            AxStepPlan::Revalidate { target, literal } => {
                let target = eval_preview_revalidation_target_with_functions(
                    target, *literal, &scope, env, functions,
                )?;
                if target.starts_with('/') {
                    redirect_to = Some(target.clone());
                }
                if let Some(runtime) = runtime {
                    runtime.revalidate(&target)?;
                }
                push_preview_explicit_invalidation(&mut invalidations, target);
            }
            AxStepPlan::Patch { signal, value } => {
                let signal =
                    eval_preview_expr_with_functions(signal, &scope, env, functions)?.as_string();
                let value = eval_preview_expr_with_functions(value, &scope, env, functions)?;
                patches.push(AxPreviewStatePatch::set(signal, value));
            }
            AxStepPlan::SessionCreate { subject, data } => {
                let runtime = runtime.ok_or_else(|| PreviewError::Runtime {
                    message: "Session.create requires a configured backend runtime".to_string(),
                })?;
                let subject =
                    eval_preview_expr_with_functions(subject, &scope, env, functions)?.as_string();
                let data = preview_value_to_json(&eval_preview_expr_with_functions(
                    data, &scope, env, functions,
                )?);
                let serde_json::Value::Object(data) = data else {
                    return Err(PreviewError::Runtime {
                        message: "Session.create data must be an object".to_string(),
                    });
                };
                let (_, cookie) = runtime.create_session(&subject, data.into_iter().collect())?;
                cookies.push(cookie);
            }
            AxStepPlan::SessionDestroy => {
                let runtime = runtime.ok_or_else(|| PreviewError::Runtime {
                    message: "Session.destroy requires a configured backend runtime".to_string(),
                })?;
                let request = request.ok_or_else(|| PreviewError::Runtime {
                    message: "Session.destroy requires an HTTP action request".to_string(),
                })?;
                cookies.push(runtime.destroy_session(request)?);
            }
            AxStepPlan::SessionRefresh => {
                let runtime = runtime.ok_or_else(|| PreviewError::Runtime {
                    message: "Session.refresh requires a configured backend runtime".into(),
                })?;
                let request = request.ok_or_else(|| PreviewError::Runtime {
                    message: "Session.refresh requires an HTTP action request".into(),
                })?;
                let (_, cookie) =
                    runtime
                        .refresh_session(request)?
                        .ok_or_else(|| PreviewError::Runtime {
                            message: "Session.refresh requires an active session".into(),
                        })?;
                cookies.push(cookie);
            }
            AxStepPlan::Require {
                value: requirement,
                fallback,
            } => {
                if preview_require_passes(&eval_preview_require_expr_with_functions(
                    requirement,
                    &scope,
                    env,
                    functions,
                )?) {
                    continue;
                }
                let error = eval_preview_action_error_fallback_with_functions(
                    fallback.as_ref(),
                    &scope,
                    env,
                    functions,
                )?;
                return Ok(AxPreviewActionResult {
                    redirect_to,
                    redirect_fallback,
                    value,
                    patches,
                    invalidations,
                    cookies,
                    error: Some(error),
                });
            }
            AxStepPlan::Return(AxReturnPlan::Redirect { target, .. }) => {
                let AxValue::String(target) =
                    eval_preview_expr_with_functions(target, &scope, env, functions)?
                else {
                    return Err(PreviewError::Runtime {
                        message: "Redirect target must be a string".to_string(),
                    });
                };
                redirect_to = Some(target);
                redirect_fallback = false;
                break;
            }
            AxStepPlan::Return(result) => {
                value = eval_preview_return_with_functions(result, &scope, env, functions)?;
            }
            AxStepPlan::Cookie { name, value } => {
                cookies.push(
                    server::AxCookie::new(
                        eval_preview_expr_with_functions(name, &scope, env, functions)?.as_string(),
                        eval_preview_expr_with_functions(value, &scope, env, functions)?
                            .as_string(),
                    )
                    .with_path("/"),
                );
            }
            AxStepPlan::ClearCookie { name } => {
                cookies.push(
                    server::AxCookie::new(
                        eval_preview_expr_with_functions(name, &scope, env, functions)?.as_string(),
                        "",
                    )
                    .with_path("/")
                    .with_max_age(0),
                );
            }
            AxStepPlan::Hook { value: hook, .. } => {
                if let Some(throttle) = axonyx_core::ax_backend_codegen::parse_login_throttle_hook(
                    &hook.code,
                )
                .map_err(|_| PreviewError::Runtime {
                    message: "invalid Login.throttle hook".into(),
                })? {
                    let AxValue::String(key) = eval_preview_expr(&throttle.key, &scope, env)?
                    else {
                        return Err(PreviewError::Runtime {
                            message: "login throttle key must be String".into(),
                        });
                    };
                    let identity = format!("action:{}:{}", action.name, hook.code);
                    let limiter = store.throttles.entry(identity).or_insert_with(|| {
                        AxPreviewThrottle(std::sync::Arc::new(
                            login_throttle::AxLoginThrottle::new(
                                throttle.attempts,
                                std::time::Duration::from_secs(throttle.seconds),
                                4096,
                            )
                            .expect("validated login throttle configuration"),
                        ))
                    });
                    match limiter.0.try_acquire(&key) {
                        Ok(()) => {}
                        Err(login_throttle::AxLoginThrottleError::Limited { retry_after }) => {
                            let seconds = (retry_after.as_secs()
                                + u64::from(retry_after.subsec_nanos() != 0))
                            .max(1);
                            return Ok(AxPreviewActionResult {
                                redirect_to: None,
                                redirect_fallback,
                                value,
                                patches,
                                invalidations,
                                cookies,
                                error: Some(AxPreviewActionError {
                                    message: "Too many requests.".into(),
                                    status: 429,
                                    value: AxValue::record([(
                                        "retryAfter",
                                        AxValue::Number(seconds as i64),
                                    )]),
                                }),
                            });
                        }
                        Err(_) => {
                            return Err(PreviewError::Runtime {
                                message: "login throttle unavailable".into(),
                            })
                        }
                    }
                }
            }
            AxStepPlan::Header { .. } | AxStepPlan::Send { .. } => {}
        }
    }

    Ok(AxPreviewActionResult {
        redirect_to,
        redirect_fallback,
        value,
        patches,
        invalidations,
        cookies,
        error: None,
    })
}

fn with_preview_globals(mut handler: AxHandlerPlan, globals: &[AxStepPlan]) -> AxHandlerPlan {
    if globals.is_empty() {
        return handler;
    }

    let mut steps = globals.to_vec();
    steps.extend(handler.steps);
    handler.steps = steps;
    handler
}

fn execute_preview_route(
    handlers: &PreviewHandlers,
    request: &server::AxHttpRequest,
    request_path: &str,
    query: &BTreeMap<String, String>,
    backend: PreviewBackendContext<'_>,
    validation: PreviewResponseValidation<'_>,
    store: &mut AxPreviewStore,
) -> Result<Option<AxPreviewHttpResponse>, PreviewError> {
    let env = backend.env;
    let runtime = backend.runtime;
    let validate_response = validation.enabled;
    let type_context = validation.type_context;
    let Some(route_match) = match_preview_route(&handlers.routes, &request.method, request_path)
    else {
        return Ok(None);
    };
    axonyx_core::ax_backend_codegen::validate_login_throttle_hooks(route_match.handler).map_err(
        |_| PreviewError::Runtime {
            message: "invalid Login.throttle hook".to_string(),
        },
    )?;

    let mut scope = BTreeMap::new();
    scope.insert("params".to_string(), AxValue::Record(route_match.params));
    scope.insert("query".to_string(), build_preview_query_record(query));
    scope.insert("request".to_string(), build_preview_request_record(request));
    if matches!(&route_match.handler.kind, AxHandlerKind::Route { returns: Some(contract), .. } if contract == "Binary")
    {
        return Err(PreviewError::Runtime {
            message: "private Binary routes require the compiled server".into(),
        });
    }
    let session = if route_match
        .handler
        .steps
        .iter()
        .any(ax_step_uses_auth_subject)
    {
        runtime
            .ok_or_else(|| PreviewError::Runtime {
                message: "Auth.subject requires a configured backend runtime".to_string(),
            })?
            .load_session(request)?
    } else {
        None
    };
    scope.insert(
        "Auth".to_string(),
        build_preview_auth_record(request, env, session.as_ref()),
    );
    if let AxHandlerKind::Route { input, .. } = &route_match.handler.kind {
        if !input.is_empty() {
            scope.insert(
                "input".to_string(),
                build_preview_route_input_record(input, request, type_context)?,
            );
        }
    }
    let mut headers = BTreeMap::new();
    let mut set_cookies = Vec::new();
    let mut after_hooks = Vec::new();
    for step in &route_match.handler.steps {
        match step {
            AxStepPlan::Let {
                binding,
                value: plan,
            } => {
                let evaluated = eval_preview_route_value(
                    plan,
                    &scope,
                    env,
                    runtime,
                    store,
                    &handlers.loaders,
                    &handlers.functions,
                )?;
                scope.insert(binding.clone(), evaluated);
            }
            AxStepPlan::Insert { collection, fields } => {
                let mut record = eval_preview_fields(fields, &scope, env)?;
                if let Some(runtime) = runtime {
                    runtime.insert(&backend::AxInsertRequest {
                        collection: collection.clone(),
                        fields: record
                            .into_iter()
                            .map(|(key, value)| (key, preview_value_to_json(&value)))
                            .collect(),
                    })?;
                } else {
                    assign_preview_id(&mut record, store.collection_items(collection).len());
                    store
                        .ensure_collection(collection)
                        .push(AxValue::Record(record));
                }
            }
            AxStepPlan::Transaction { operations } => {
                let functions = BTreeMap::new();
                execute_preview_transaction(operations, &scope, env, runtime, store, &functions)?;
            }
            AxStepPlan::Update {
                collection,
                fields,
                filters,
            } => {
                let fields = eval_preview_fields(fields, &scope, env)?;
                let filters = eval_preview_filters(filters, &scope, env)?;
                if let Some(runtime) = runtime {
                    runtime.update(&backend::AxUpdateRequest {
                        collection: collection.clone(),
                        fields: fields
                            .into_iter()
                            .map(|(key, value)| (key, preview_value_to_json(&value)))
                            .collect(),
                        filters: filters
                            .into_iter()
                            .map(|filter| backend::AxQueryFilterRequest {
                                field: filter.field,
                                op: preview_filter_op_to_runtime(filter.op),
                                value: preview_value_to_json(&filter.value),
                            })
                            .collect(),
                    })?;
                } else {
                    for item in store.ensure_collection(collection).iter_mut() {
                        if preview_record_matches_all(item, &filters) {
                            apply_preview_fields(item, &fields);
                        }
                    }
                }
            }
            AxStepPlan::Delete {
                collection,
                filters,
            } => {
                let filters = eval_preview_filters(filters, &scope, env)?;
                if let Some(runtime) = runtime {
                    runtime.delete(&backend::AxDeleteRequest {
                        collection: collection.clone(),
                        filters: filters
                            .into_iter()
                            .map(|filter| backend::AxQueryFilterRequest {
                                field: filter.field,
                                op: preview_filter_op_to_runtime(filter.op),
                                value: preview_value_to_json(&filter.value),
                            })
                            .collect(),
                    })?;
                } else {
                    store
                        .ensure_collection(collection)
                        .retain(|item| !preview_record_matches_all(item, &filters));
                }
            }
            AxStepPlan::Hook { phase, value } => match phase {
                AxHookPhasePlan::Before => {
                    if let Some(throttle) =
                        axonyx_core::ax_backend_codegen::parse_login_throttle_hook(&value.code)
                            .map_err(|_| PreviewError::Runtime {
                                message: "invalid Login.throttle hook".to_string(),
                            })?
                    {
                        let key = eval_preview_expr(&throttle.key, &scope, env)?;
                        let AxValue::String(key) = key else {
                            return Err(PreviewError::Runtime {
                                message: "login throttle key must be String".to_string(),
                            });
                        };
                        let identity = format!("{}:{}", route_match.handler.name, value.code);
                        let limiter = store.throttles.entry(identity).or_insert_with(|| {
                            AxPreviewThrottle(std::sync::Arc::new(
                                login_throttle::AxLoginThrottle::new(
                                    throttle.attempts,
                                    std::time::Duration::from_secs(throttle.seconds),
                                    4096,
                                )
                                .expect("validated login throttle configuration"),
                            ))
                        });
                        match limiter.0.try_acquire(&key) {
                            Ok(()) => {}
                            Err(login_throttle::AxLoginThrottleError::Limited { retry_after }) => {
                                let seconds = (retry_after.as_secs()
                                    + u64::from(retry_after.subsec_nanos() != 0))
                                .max(1);
                                let mut response = render_preview_json_response(&AxValue::Record(
                                    BTreeMap::from([(
                                        "error".to_string(),
                                        AxValue::String("too many requests".to_string()),
                                    )]),
                                ))?;
                                response.status = 429;
                                response
                                    .headers
                                    .insert("Retry-After".to_string(), seconds.to_string());
                                response
                                    .headers
                                    .insert("Cache-Control".to_string(), "no-store".to_string());
                                return Ok(Some(apply_preview_response_metadata(
                                    response,
                                    headers,
                                    set_cookies,
                                )));
                            }
                            Err(_) => {
                                return Err(PreviewError::Runtime {
                                    message: "login throttle unavailable".to_string(),
                                })
                            }
                        }
                        continue;
                    }
                    if let Some(response) =
                        apply_preview_route_hook(value, &scope, env, &mut headers)?
                    {
                        apply_preview_route_after_hooks(&after_hooks, &scope, env, &mut headers)?;
                        let response =
                            apply_preview_response_metadata(response, headers, set_cookies);
                        return Ok(Some(validate_preview_api_response(
                            route_match.handler,
                            response,
                            validate_response,
                            type_context,
                        )));
                    }
                }
                AxHookPhasePlan::After => {
                    if axonyx_core::ax_backend_codegen::parse_login_throttle_hook(&value.code)
                        .map_err(|_| PreviewError::Runtime {
                            message: "invalid Login.throttle hook".to_string(),
                        })?
                        .is_some()
                    {
                        return Err(PreviewError::Runtime {
                            message: "Login.throttle requires a before hook".to_string(),
                        });
                    }
                    after_hooks.push(value);
                }
            },
            AxStepPlan::Header { name, value } => {
                headers.insert(
                    eval_preview_expr(name, &scope, env)?.as_string(),
                    eval_preview_expr(value, &scope, env)?.as_string(),
                );
            }
            AxStepPlan::Cookie { name, value } => {
                set_cookies.push(
                    server::AxCookie::new(
                        eval_preview_expr(name, &scope, env)?.as_string(),
                        eval_preview_expr(value, &scope, env)?.as_string(),
                    )
                    .with_path("/")
                    .render(),
                );
            }
            AxStepPlan::ClearCookie { name } => {
                set_cookies.push(
                    server::AxCookie::new(eval_preview_expr(name, &scope, env)?.as_string(), "")
                        .with_path("/")
                        .with_max_age(0)
                        .render(),
                );
            }
            AxStepPlan::SessionCreate { subject, data } => {
                let runtime = runtime.ok_or_else(|| PreviewError::Runtime {
                    message: "Session.create requires a configured backend runtime".to_string(),
                })?;
                let subject = eval_preview_expr(subject, &scope, env)?.as_string();
                let data = preview_value_to_json(&eval_preview_expr(data, &scope, env)?);
                let serde_json::Value::Object(data) = data else {
                    return Err(PreviewError::Runtime {
                        message: "Session.create data must be an object".to_string(),
                    });
                };
                let (_, cookie) = runtime.create_session(&subject, data.into_iter().collect())?;
                set_cookies.push(cookie.render());
            }
            AxStepPlan::SessionDestroy => {
                let runtime = runtime.ok_or_else(|| PreviewError::Runtime {
                    message: "Session.destroy requires a configured backend runtime".to_string(),
                })?;
                set_cookies.push(runtime.destroy_session(request)?.render());
            }
            AxStepPlan::SessionRefresh => {
                let runtime = runtime.ok_or_else(|| PreviewError::Runtime {
                    message: "Session.refresh requires a configured backend runtime".into(),
                })?;
                let (_, cookie) =
                    runtime
                        .refresh_session(request)?
                        .ok_or_else(|| PreviewError::Runtime {
                            message: "Session.refresh requires an active session".into(),
                        })?;
                set_cookies.push(cookie.render());
            }
            AxStepPlan::Require { value, fallback } => {
                if !preview_require_passes(&eval_preview_require_expr(value, &scope, env)?) {
                    let response = render_preview_require_fallback(fallback.as_ref(), &scope, env)?;
                    apply_preview_route_after_hooks(&after_hooks, &scope, env, &mut headers)?;
                    let response = apply_preview_response_metadata(response, headers, set_cookies);
                    return Ok(Some(validate_preview_api_response(
                        route_match.handler,
                        response,
                        validate_response,
                        type_context,
                    )));
                }
            }
            AxStepPlan::Return(result) => {
                apply_preview_route_after_hooks(&after_hooks, &scope, env, &mut headers)?;
                return render_preview_route_return(result, &scope, env, headers, set_cookies).map(
                    |response| {
                        response.map(|response| {
                            validate_preview_api_response(
                                route_match.handler,
                                response,
                                validate_response,
                                type_context,
                            )
                        })
                    },
                );
            }
            AxStepPlan::Revalidate { .. } | AxStepPlan::Patch { .. } | AxStepPlan::Send { .. } => {}
        }
    }

    apply_preview_route_after_hooks(&after_hooks, &scope, env, &mut headers)?;
    let response = apply_preview_response_metadata(
        render_preview_json_response(&AxValue::Null)?,
        headers,
        set_cookies,
    );
    Ok(Some(validate_preview_api_response(
        route_match.handler,
        response,
        validate_response,
        type_context,
    )))
}

fn validate_preview_api_response(
    handler: &AxHandlerPlan,
    response: AxPreviewHttpResponse,
    enabled: bool,
    context: &AxDataContext,
) -> AxPreviewHttpResponse {
    let AxHandlerKind::Route {
        returns: Some(contract),
        method,
        path,
        ..
    } = &handler.kind
    else {
        return response;
    };
    if !enabled {
        return response;
    }
    if let Err(error) = validate_api_response_bytes(
        response.status,
        &response.content_type,
        &response.body,
        contract,
        context,
    ) {
        eprintln!("Axonyx API response validation failed for {method} {path}: {error}");
        return AxPreviewHttpResponse {
            status: 500,
            content_type: "application/json; charset=utf-8".to_string(),
            headers: BTreeMap::from([("Cache-Control".to_string(), "no-store".to_string())]),
            set_cookies: Vec::new(),
            body: br#"{"error":"internal_server_error","message":"API response did not satisfy its declared contract."}"#.to_vec(),
        };
    }
    response
}

fn render_preview_require_fallback(
    fallback: Option<&AxReturnPlan>,
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
) -> Result<AxPreviewHttpResponse, PreviewError> {
    let mut response = match fallback {
        Some(AxReturnPlan::PrivateResponse { .. } | AxReturnPlan::PublicResponse { .. }) => {
            return Err(PreviewError::Runtime {
                message: "private Binary routes require the compiled server".into(),
            })
        }
        Some(AxReturnPlan::Expr(expr)) | Some(AxReturnPlan::Json(expr)) => {
            render_preview_json_response(&eval_preview_expr(expr, scope, env)?)?
        }
        Some(AxReturnPlan::Redirect { target, status }) => {
            let target = eval_preview_expr(target, scope, env)?.as_string();
            AxPreviewHttpResponse {
                status: status.unwrap_or(303),
                content_type: "text/plain; charset=utf-8".to_string(),
                headers: BTreeMap::from([("Location".to_string(), target)]),
                set_cookies: Vec::new(),
                body: Vec::new(),
            }
        }
        Some(AxReturnPlan::NoContent) => AxPreviewHttpResponse {
            status: 204,
            content_type: "text/plain; charset=utf-8".to_string(),
            headers: BTreeMap::new(),
            set_cookies: Vec::new(),
            body: Vec::new(),
        },
        Some(AxReturnPlan::NotFound) => AxPreviewHttpResponse {
            status: 404,
            content_type: "text/plain; charset=utf-8".to_string(),
            headers: BTreeMap::new(),
            set_cookies: Vec::new(),
            body: b"not found".to_vec(),
        },
        Some(AxReturnPlan::Forbidden) => AxPreviewHttpResponse {
            status: 403,
            content_type: "application/json; charset=utf-8".to_string(),
            headers: BTreeMap::new(),
            set_cookies: Vec::new(),
            body: br#"{"error":"forbidden"}"#.to_vec(),
        },
        Some(AxReturnPlan::Ok) => {
            render_preview_json_response(&AxValue::record([("ok", AxValue::Bool(true))]))?
        }
        None => {
            let mut response = render_preview_json_response(&AxValue::record([(
                "error",
                AxValue::String("unauthorized".to_string()),
            )]))?;
            response.status = 401;
            response
        }
    };

    if matches!(
        fallback,
        Some(AxReturnPlan::Expr(_)) | Some(AxReturnPlan::Json(_))
    ) {
        response.status = match fallback {
            Some(AxReturnPlan::Expr(expr)) | Some(AxReturnPlan::Json(expr))
                if parse_preview_call_args(expr.code.trim(), "invalid").is_some() =>
            {
                422
            }
            _ => 401,
        };
    }

    Ok(response)
}

fn apply_preview_route_hook(
    hook: &AxRustExpr,
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
    headers: &mut BTreeMap<String, String>,
) -> Result<Option<AxPreviewHttpResponse>, PreviewError> {
    match hook.code.trim() {
        "Security.headers" => {
            headers.insert("X-Content-Type-Options".to_string(), "nosniff".to_string());
            headers.insert(
                "Referrer-Policy".to_string(),
                "strict-origin-when-cross-origin".to_string(),
            );
            Ok(None)
        }
        "Cache.noStore" => {
            headers.insert("Cache-Control".to_string(), "no-store".to_string());
            Ok(None)
        }
        "Auth.session" | "Auth.bearer" | "Auth.signedSession" | "Auth.subject" => {
            if !preview_require_passes(&eval_preview_require_expr(hook, scope, env)?) {
                return render_preview_require_fallback(None, scope, env).map(Some);
            }
            Ok(None)
        }
        _ => Ok(None),
    }
}

fn apply_preview_route_after_hooks(
    hooks: &[&AxRustExpr],
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
    headers: &mut BTreeMap<String, String>,
) -> Result<(), PreviewError> {
    for hook in hooks {
        let _ = apply_preview_route_hook(hook, scope, env, headers)?;
    }
    Ok(())
}

fn eval_preview_require_expr(
    expr: &AxRustExpr,
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
) -> Result<AxValue, PreviewError> {
    let functions = BTreeMap::new();
    eval_preview_require_expr_with_functions(expr, scope, env, &functions)
}

fn eval_preview_require_expr_with_functions(
    expr: &AxRustExpr,
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
    functions: &BTreeMap<String, AxFunctionPlan>,
) -> Result<AxValue, PreviewError> {
    match eval_preview_expr_with_functions(expr, scope, env, functions) {
        Ok(value) => Ok(value),
        Err(_error) if expr.code.trim().starts_with("request.") => {
            Ok(AxValue::String(String::new()))
        }
        Err(error) => Err(error),
    }
}

fn preview_require_passes(value: &AxValue) -> bool {
    match value {
        AxValue::Null => false,
        AxValue::Bool(value) => *value,
        AxValue::String(value) => !value.is_empty(),
        AxValue::Number(_) => true,
        AxValue::Float(_) => true,
        AxValue::Record(fields) => !fields.is_empty(),
        AxValue::List(items) => !items.is_empty(),
    }
}

fn eval_preview_action_error_fallback_with_functions(
    fallback: Option<&AxReturnPlan>,
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
    functions: &BTreeMap<String, AxFunctionPlan>,
) -> Result<AxPreviewActionError, PreviewError> {
    if matches!(fallback, Some(AxReturnPlan::NotFound)) {
        return Ok(AxPreviewActionError {
            message: "Resource not found.".to_string(),
            value: AxValue::String("not_found".to_string()),
            status: 404,
        });
    }
    if matches!(fallback, Some(AxReturnPlan::Forbidden)) {
        return Ok(AxPreviewActionError::forbidden());
    }

    let value = match fallback {
        Some(AxReturnPlan::PrivateResponse { .. } | AxReturnPlan::PublicResponse { .. }) => {
            return Err(PreviewError::Runtime {
                message: "private Binary routes require the compiled server".into(),
            })
        }
        Some(AxReturnPlan::Expr(expr)) | Some(AxReturnPlan::Json(expr)) => {
            eval_preview_expr_with_functions(expr, scope, env, functions)?
        }
        Some(AxReturnPlan::Redirect { target, .. }) => AxValue::String(
            eval_preview_expr_with_functions(target, scope, env, functions)?.as_string(),
        ),
        Some(AxReturnPlan::Ok)
        | Some(AxReturnPlan::NoContent)
        | Some(AxReturnPlan::NotFound)
        | Some(AxReturnPlan::Forbidden)
        | None => AxValue::String("Action requirement failed.".to_string()),
    };
    let message = match &value {
        AxValue::Record(fields) => fields
            .get("error")
            .or_else(|| fields.get("message"))
            .map(AxValue::as_string)
            .unwrap_or_else(|| "Action requirement failed.".to_string()),
        other => other.as_string(),
    };

    Ok(AxPreviewActionError::validation(message, value))
}

#[allow(clippy::too_many_arguments)]
fn eval_preview_route_value(
    value: &AxValuePlan,
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
    runtime: Option<&dyn backend::AxBackendRuntime>,
    store: &AxPreviewStore,
    loaders: &BTreeMap<String, AxHandlerPlan>,
    functions: &BTreeMap<String, AxFunctionPlan>,
) -> Result<AxValue, PreviewError> {
    let AxValuePlan::Call { path, args } = value else {
        return eval_preview_value_with_functions(value, scope, env, runtime, store, functions);
    };
    let Some(name) = path.first().filter(|_| path.len() == 1) else {
        return eval_preview_value_with_functions(value, scope, env, runtime, store, functions);
    };
    let Some(loader) = loaders.get(name) else {
        return eval_preview_value_with_functions(value, scope, env, runtime, store, functions);
    };
    let args = args
        .iter()
        .map(|arg| eval_preview_expr_with_functions(arg, scope, env, functions))
        .collect::<Result<Vec<_>, _>>()?;
    execute_preview_loader(loader, &args, scope, env, runtime, store, functions)
}

fn eval_preview_value_with_functions(
    value: &AxValuePlan,
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
    runtime: Option<&dyn backend::AxBackendRuntime>,
    store: &AxPreviewStore,
    functions: &BTreeMap<String, AxFunctionPlan>,
) -> Result<AxValue, PreviewError> {
    match value {
        AxValuePlan::Expr(expr) => eval_preview_expr_with_functions(expr, scope, env, functions),
        AxValuePlan::Call { path, args } if path == &["Native", "call"] => {
            let name = axonyx_core::ax_native::native_call_name(args).ok_or_else(|| {
                PreviewError::Runtime { message: "Native.call requires a literal registered function name and one payload in a backend data binding".to_string() }
            })?;
            let runtime = runtime.ok_or_else(|| PreviewError::Runtime {
                message: "native functions are unavailable for this backend runtime".to_string(),
            })?;
            let input = eval_preview_expr_with_functions(&args[1], scope, env, functions)?;
            runtime
                .runtime_native_call(&name, preview_value_to_json(&input))
                .map(preview_json_to_value)
                .map_err(|error| PreviewError::Runtime {
                    message: error.to_string(),
                })
        }
        AxValuePlan::Call { path, args } if path == &["Password", "verifyOptional"] => {
            let invalid = || {
                PreviewError::Runtime { message: "Password.verifyOptional requires (String password, optionalRecord?.stringField)".to_string() }
            };
            let [password, hash] = args.as_slice() else {
                return Err(invalid());
            };
            let AxValue::String(password) =
                eval_preview_expr_with_functions(password, scope, env, functions)?
            else {
                return Err(invalid());
            };
            let (binding, field) = hash.code.split_once("?.").ok_or_else(invalid)?;
            let hash = match scope.get(binding) {
                Some(AxValue::Null) => None,
                Some(AxValue::Record(record)) => match record.get(field) {
                    Some(AxValue::String(hash)) => Some(hash.as_str()),
                    _ => return Err(invalid()),
                },
                _ => return Err(invalid()),
            };
            password::AxPassword::verify_optional(&password, hash)
                .map(AxValue::Bool)
                .map_err(|_| PreviewError::Runtime {
                    message: "password verification failed".to_string(),
                })
        }
        AxValuePlan::Call { path, args } if path == &["Uuid", "new"] => {
            if !args.is_empty() {
                return Err(PreviewError::Runtime {
                    message: "Uuid.new requires no arguments".to_string(),
                });
            }
            Ok(AxValue::String(new_uuid()))
        }
        AxValuePlan::Call { path, args } if path == &["Password", "hash"] => {
            let [password] = args.as_slice() else {
                return Err(PreviewError::Runtime {
                    message: "Password.hash requires exactly one String argument".to_string(),
                });
            };
            let AxValue::String(password) =
                eval_preview_expr_with_functions(password, scope, env, functions)?
            else {
                return Err(PreviewError::Runtime {
                    message: "Password.hash requires String argument".to_string(),
                });
            };
            password::AxPassword::hash(&password)
                .map(AxValue::String)
                .map_err(|_| PreviewError::Runtime {
                    message: "password hashing failed".to_string(),
                })
        }
        AxValuePlan::Call { path, args } if path == &["Password", "verify"] => {
            let [password, hash] = args.as_slice() else {
                return Err(PreviewError::Runtime {
                    message: "Password.verify requires exactly two String arguments".to_string(),
                });
            };
            let password = eval_preview_expr_with_functions(password, scope, env, functions)?;
            let hash = eval_preview_expr_with_functions(hash, scope, env, functions)?;
            let (AxValue::String(password), AxValue::String(hash)) = (password, hash) else {
                return Err(PreviewError::Runtime {
                    message: "Password.verify requires String arguments".to_string(),
                });
            };
            password::AxPassword::verify(&password, &hash)
                .map(AxValue::Bool)
                .map_err(|_| PreviewError::Runtime {
                    message: "password verification failed".to_string(),
                })
        }
        AxValuePlan::Call { path, args } => {
            eval_preview_expr_with_functions(&preview_call_expr(path, args), scope, env, functions)
        }
        AxValuePlan::Query(query) => {
            eval_preview_query_with_functions(query, scope, env, runtime, store, functions)
        }
        AxValuePlan::StorageSave { .. } => Err(PreviewError::Runtime {
            message: "Storage.save is only evaluated by an HTTP action runtime".to_string(),
        }),
    }
}

fn preview_call_expr(path: &[String], args: &[AxRustExpr]) -> AxRustExpr {
    let target = path.join("::");
    let args = args
        .iter()
        .map(|arg| arg.code.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    AxRustExpr::new(format!("{target}({args})"))
}

fn eval_preview_return_with_functions(
    value: &AxReturnPlan,
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
    functions: &BTreeMap<String, AxFunctionPlan>,
) -> Result<AxValue, PreviewError> {
    match value {
        AxReturnPlan::Expr(expr) => eval_preview_expr_with_functions(expr, scope, env, functions),
        AxReturnPlan::Json(expr) => eval_preview_expr_with_functions(expr, scope, env, functions),
        AxReturnPlan::PrivateResponse { .. }
        | AxReturnPlan::PublicResponse { .. }
        | AxReturnPlan::Redirect { .. }
        | AxReturnPlan::NoContent
        | AxReturnPlan::NotFound
        | AxReturnPlan::Forbidden => Err(PreviewError::Runtime {
            message: "HTTP response helpers are only supported in route blocks".to_string(),
        }),
        AxReturnPlan::Ok => Ok(AxValue::record([("ok", AxValue::Bool(true))])),
    }
}

fn render_preview_route_return(
    value: &AxReturnPlan,
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
    headers: BTreeMap<String, String>,
    set_cookies: Vec<String>,
) -> Result<Option<AxPreviewHttpResponse>, PreviewError> {
    let response = match value {
        AxReturnPlan::PrivateResponse { .. } | AxReturnPlan::PublicResponse { .. } => {
            return Err(PreviewError::Runtime {
                message: "private Binary routes require the compiled server".into(),
            })
        }
        AxReturnPlan::Expr(expr) | AxReturnPlan::Json(expr) => {
            render_preview_json_response(&eval_preview_expr(expr, scope, env)?)?
        }
        AxReturnPlan::Redirect { target, status } => {
            let target = eval_preview_expr(target, scope, env)?.as_string();
            AxPreviewHttpResponse {
                status: status.unwrap_or(303),
                content_type: "text/plain; charset=utf-8".to_string(),
                headers: BTreeMap::from([("Location".to_string(), target)]),
                set_cookies: Vec::new(),
                body: Vec::new(),
            }
        }
        AxReturnPlan::NoContent => AxPreviewHttpResponse {
            status: 204,
            content_type: "text/plain; charset=utf-8".to_string(),
            headers: BTreeMap::new(),
            set_cookies: Vec::new(),
            body: Vec::new(),
        },
        AxReturnPlan::NotFound => AxPreviewHttpResponse {
            status: 404,
            content_type: "text/plain; charset=utf-8".to_string(),
            headers: BTreeMap::new(),
            set_cookies: Vec::new(),
            body: b"not found".to_vec(),
        },
        AxReturnPlan::Forbidden => AxPreviewHttpResponse {
            status: 403,
            content_type: "application/json; charset=utf-8".to_string(),
            headers: BTreeMap::new(),
            set_cookies: Vec::new(),
            body: br#"{"error":"forbidden"}"#.to_vec(),
        },
        AxReturnPlan::Ok => {
            render_preview_json_response(&AxValue::record([("ok", AxValue::Bool(true))]))?
        }
    };

    Ok(Some(apply_preview_response_metadata(
        response,
        headers,
        set_cookies,
    )))
}

fn apply_preview_response_metadata(
    mut response: AxPreviewHttpResponse,
    headers: BTreeMap<String, String>,
    set_cookies: Vec<String>,
) -> AxPreviewHttpResponse {
    for (name, value) in headers {
        response.headers.insert(name, value);
    }
    response.set_cookies.extend(set_cookies);
    response
}

fn eval_preview_query_with_functions(
    query: &AxQueryPlan,
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
    runtime: Option<&dyn backend::AxBackendRuntime>,
    store: &AxPreviewStore,
    functions: &BTreeMap<String, AxFunctionPlan>,
) -> Result<AxValue, PreviewError> {
    if let Some(runtime) = runtime {
        match &query.source {
            AxQuerySourcePlan::Stream { collection } => {
                let request =
                    preview_query_to_runtime_request(collection, query, scope, env, functions)?;
                return Ok(preview_json_to_value(runtime.load(&request)?));
            }
            AxQuerySourcePlan::RawSql { sql, params } => {
                let params = params
                    .iter()
                    .map(|param| {
                        eval_preview_expr_with_functions(param, scope, env, functions)
                            .map(|value| preview_value_to_json(&value))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                return Ok(preview_json_to_value(runtime.query(
                    &backend::AxRawSqlRequest {
                        sql: sql.clone(),
                        params,
                    },
                )?));
            }
            AxQuerySourcePlan::ContentCollection { .. } => {}
        }
    }

    let collection = match &query.source {
        AxQuerySourcePlan::Stream { collection } => collection,
        AxQuerySourcePlan::ContentCollection { collection } => collection,
        AxQuerySourcePlan::RawSql { .. } => return Ok(AxValue::List(Vec::new())),
    };
    let items = store.collection_items(collection);
    let mut rows = items
        .into_iter()
        .map(|item| (item, BTreeMap::<String, AxValue>::new()))
        .collect::<Vec<_>>();

    for join in &query.joins {
        let targets = store.collection_items(&join.collection);
        rows = rows
            .into_iter()
            .filter_map(|(item, mut joined)| {
                let target = targets.iter().find(|target| {
                    join.columns.iter().all(|column| {
                        let source = preview_record_field(&item, &column.source);
                        let target = preview_record_field(target, &column.target);
                        matches!((source, target), (Some(source), Some(target)) if !matches!(source, AxValue::Null) && !matches!(target, AxValue::Null) && source == target)
                    })
                })?;
                joined.insert(join.collection.clone(), target.clone());
                Some((item, joined))
            })
            .collect();
    }

    for filter in &query.filters {
        let expected = eval_preview_expr_with_functions(&filter.value, scope, env, functions)?;
        rows.retain(|(item, joined)| {
            preview_query_record_matches(
                collection,
                item,
                joined,
                &filter.field,
                filter.op,
                &expected,
            )
        });
    }

    for order in query.orders.iter().rev() {
        rows.sort_by(|(left, left_joined), (right, right_joined)| {
            let left_value =
                preview_query_record_field(collection, left, left_joined, &order.field)
                    .map(AxValue::as_string)
                    .unwrap_or_default();
            let right_value =
                preview_query_record_field(collection, right, right_joined, &order.field)
                    .map(AxValue::as_string)
                    .unwrap_or_default();

            match order.direction {
                AxQueryOrderDirectionPlan::Asc => left_value.cmp(&right_value),
                AxQueryOrderDirectionPlan::Desc => right_value.cmp(&left_value),
            }
        });
    }

    if let Some(offset) = query.offset {
        rows = rows.into_iter().skip(offset as usize).collect();
    }

    if let Some(limit) = query.limit {
        rows.truncate(limit as usize);
    }

    let items = rows.into_iter().map(|(item, _)| item).collect();
    Ok(apply_preview_query_mode(query.mode, items))
}

fn preview_query_record_matches(
    source: &str,
    item: &AxValue,
    joined: &BTreeMap<String, AxValue>,
    field: &str,
    op: AxQueryFilterOpPlan,
    expected: &AxValue,
) -> bool {
    let value = preview_query_record_field(source, item, joined, field);
    match op {
        AxQueryFilterOpPlan::IsNull => matches!(value, None | Some(AxValue::Null)),
        AxQueryFilterOpPlan::IsNotNull => !matches!(value, None | Some(AxValue::Null)),
        AxQueryFilterOpPlan::Eq => value.is_some_and(|value| value == expected),
        AxQueryFilterOpPlan::Ne => value.is_some_and(|value| value != expected),
        AxQueryFilterOpPlan::In => match (value, expected) {
            (Some(value), AxValue::List(items)) => items.iter().any(|item| item == value),
            _ => false,
        },
        AxQueryFilterOpPlan::NotIn => match (value, expected) {
            (Some(value), AxValue::List(items)) => !items.iter().any(|item| item == value),
            _ => false,
        },
    }
}

fn preview_query_record_field<'a>(
    source: &str,
    item: &'a AxValue,
    joined: &'a BTreeMap<String, AxValue>,
    field: &str,
) -> Option<&'a AxValue> {
    let Some((qualifier, field)) = field.split_once('.') else {
        return preview_record_field(item, field);
    };
    if qualifier == source {
        preview_record_field(item, field)
    } else {
        joined
            .get(qualifier)
            .and_then(|record| preview_record_field(record, field))
    }
}

fn apply_preview_query_mode(mode: AxQueryModePlan, items: Vec<AxValue>) -> AxValue {
    match mode {
        AxQueryModePlan::Many => AxValue::List(items),
        AxQueryModePlan::First => items.into_iter().next().unwrap_or(AxValue::Null),
    }
}

fn preview_query_to_runtime_request(
    collection: &str,
    query: &AxQueryPlan,
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
    functions: &BTreeMap<String, AxFunctionPlan>,
) -> Result<backend::AxQueryRequest, PreviewError> {
    Ok(backend::AxQueryRequest {
        collection: collection.to_string(),
        joins: query
            .joins
            .iter()
            .map(|join| backend::AxQueryJoinRequest {
                collection: join.collection.clone(),
                columns: join
                    .columns
                    .iter()
                    .map(|column| backend::AxQueryJoinColumnRequest {
                        source: column.source.clone(),
                        target: column.target.clone(),
                    })
                    .collect(),
            })
            .collect(),
        filters: query
            .filters
            .iter()
            .map(|filter| {
                Ok(backend::AxQueryFilterRequest {
                    field: filter.field.clone(),
                    op: preview_filter_op_to_runtime(filter.op),
                    value: preview_value_to_json(&eval_preview_expr_with_functions(
                        &filter.value,
                        scope,
                        env,
                        functions,
                    )?),
                })
            })
            .collect::<Result<Vec<_>, PreviewError>>()?,
        orders: query
            .orders
            .iter()
            .map(|order| backend::AxQueryOrderRequest {
                field: order.field.clone(),
                direction: match order.direction {
                    AxQueryOrderDirectionPlan::Asc => backend::AxQueryOrderDirection::Asc,
                    AxQueryOrderDirectionPlan::Desc => backend::AxQueryOrderDirection::Desc,
                },
            })
            .collect(),
        limit: query.limit,
        offset: query.offset,
        mode: match query.mode {
            AxQueryModePlan::Many => backend::AxQueryMode::Many,
            AxQueryModePlan::First => backend::AxQueryMode::First,
        },
    })
}

fn preview_filter_op_to_runtime(op: AxQueryFilterOpPlan) -> backend::AxQueryFilterOp {
    match op {
        AxQueryFilterOpPlan::Eq => backend::AxQueryFilterOp::Eq,
        AxQueryFilterOpPlan::Ne => backend::AxQueryFilterOp::Ne,
        AxQueryFilterOpPlan::In => backend::AxQueryFilterOp::In,
        AxQueryFilterOpPlan::NotIn => backend::AxQueryFilterOp::NotIn,
        AxQueryFilterOpPlan::IsNull => backend::AxQueryFilterOp::IsNull,
        AxQueryFilterOpPlan::IsNotNull => backend::AxQueryFilterOp::IsNotNull,
    }
}

fn preview_record_matches(
    item: &AxValue,
    field: &str,
    op: AxQueryFilterOpPlan,
    expected: &AxValue,
) -> bool {
    match op {
        AxQueryFilterOpPlan::IsNull => {
            matches!(
                preview_record_field(item, field),
                None | Some(AxValue::Null)
            )
        }
        AxQueryFilterOpPlan::IsNotNull => !matches!(
            preview_record_field(item, field),
            None | Some(AxValue::Null)
        ),
        _ => {
            let Some(value) = preview_record_field(item, field) else {
                return false;
            };
            match op {
                AxQueryFilterOpPlan::Eq => value == expected,
                AxQueryFilterOpPlan::Ne => value != expected,
                AxQueryFilterOpPlan::In => match expected {
                    AxValue::List(items) => items.iter().any(|item| item == value),
                    _ => false,
                },
                AxQueryFilterOpPlan::NotIn => match expected {
                    AxValue::List(items) => !items.iter().any(|item| item == value),
                    _ => false,
                },
                AxQueryFilterOpPlan::IsNull | AxQueryFilterOpPlan::IsNotNull => unreachable!(),
            }
        }
    }
}

fn preview_record_field<'a>(item: &'a AxValue, field: &str) -> Option<&'a AxValue> {
    match item {
        AxValue::Record(fields) => fields.get(field),
        _ => None,
    }
}

fn eval_preview_expr(
    expr: &AxRustExpr,
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
) -> Result<AxValue, PreviewError> {
    let functions = BTreeMap::new();
    eval_preview_expr_with_functions(expr, scope, env, &functions)
}

fn eval_preview_expr_with_functions(
    expr: &AxRustExpr,
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
    functions: &BTreeMap<String, AxFunctionPlan>,
) -> Result<AxValue, PreviewError> {
    let code = expr.code.trim();

    // Lowering emits Rust grouping and operators, not authoring syntax.
    if let Ok(parsed) = syn::parse_str::<syn::Expr>(code) {
        match parsed {
            syn::Expr::Field(field) if preview_scoped_member_base(&field.base, scope) => {
                let value = eval_preview_expr_with_functions(
                    &AxRustExpr::new(preview_rust_expr_source(&field.base)),
                    scope,
                    env,
                    functions,
                )?;
                let syn::Member::Named(name) = field.member else {
                    return Err(PreviewError::Runtime {
                        message: "record member expects a field name".into(),
                    });
                };
                return match value {
                    AxValue::Record(fields) => Ok(fields
                        .get(&name.to_string())
                        .cloned()
                        .unwrap_or(AxValue::Null)),
                    AxValue::Null => Ok(AxValue::Null),
                    _ => Err(PreviewError::Runtime {
                        message: "member access expects a record".into(),
                    }),
                };
            }
            syn::Expr::Try(expr) => {
                if matches!(expr.expr.as_ref(), syn::Expr::Call(call)
                    if matches!(call.func.as_ref(), syn::Expr::Path(path) if path.path.is_ident("__ax_length") || path.path.is_ident("__ax_is_null")))
                {
                    return eval_preview_expr_with_functions(
                        &AxRustExpr::new(preview_rust_expr_source(&expr.expr)),
                        scope,
                        env,
                        functions,
                    );
                }
            }
            syn::Expr::Index(expr) => {
                let value = eval_preview_expr_with_functions(
                    &AxRustExpr::new(preview_rust_expr_source(&expr.expr)),
                    scope,
                    env,
                    functions,
                )?;
                let index = eval_preview_expr_with_functions(
                    &AxRustExpr::new(preview_rust_expr_source(&expr.index)),
                    scope,
                    env,
                    functions,
                )?;
                return match (value, index) {
                    (AxValue::Record(fields), AxValue::String(key)) => {
                        Ok(fields.get(&key).cloned().unwrap_or(AxValue::Null))
                    }
                    (AxValue::List(items), AxValue::Number(index)) if index >= 0 => {
                        Ok(usize::try_from(index)
                            .ok()
                            .and_then(|index| items.get(index))
                            .cloned()
                            .unwrap_or(AxValue::Null))
                    }
                    _ => Err(PreviewError::Runtime {
                        message: "index expects a record key or nonnegative list index".to_string(),
                    }),
                };
            }
            syn::Expr::Paren(paren) => {
                return eval_preview_expr_with_functions(
                    &AxRustExpr::new(preview_rust_expr_source(&paren.expr)),
                    scope,
                    env,
                    functions,
                );
            }
            syn::Expr::Binary(binary) => {
                return eval_preview_binary(&binary, scope, env, functions);
            }
            syn::Expr::Unary(unary) if matches!(unary.op, syn::UnOp::Not(_)) => {
                let value = eval_preview_expr_with_functions(
                    &AxRustExpr::new(preview_rust_expr_source(&unary.expr)),
                    scope,
                    env,
                    functions,
                )?;
                if let AxValue::Bool(value) = value {
                    return Ok(AxValue::Bool(!value));
                }
                return Err(PreviewError::Runtime {
                    message: "logical negation expects a Bool".to_string(),
                });
            }
            _ => {}
        }
    }

    if let Some(value) = parse_preview_string(code) {
        return Ok(AxValue::String(value));
    }

    if code == "serde_json::Value::Null" {
        return Ok(AxValue::Null);
    }
    if let Some(args) = parse_preview_call_args(code, "__ax_is_null") {
        let [arg] = args.as_slice() else {
            return Err(PreviewError::Runtime {
                message: "null predicate expects one value".to_string(),
            });
        };
        let value = eval_preview_expr_with_functions(&AxRustExpr::new(arg), scope, env, functions)?;
        return Ok(AxValue::Bool(matches!(value, AxValue::Null)));
    }
    if let Some(args) = parse_preview_call_args(code, "__ax_length") {
        let [arg] = args.as_slice() else {
            return Err(PreviewError::Runtime {
                message: "length expects one value".to_string(),
            });
        };
        let value = eval_preview_expr_with_functions(&AxRustExpr::new(arg), scope, env, functions)?;
        let length = match value {
            AxValue::String(value) => value.encode_utf16().count(),
            AxValue::List(items) => items.len(),
            _ => {
                return Err(PreviewError::Runtime {
                    message: "length expects String or List".to_string(),
                })
            }
        };
        return i64::try_from(length)
            .map(AxValue::Number)
            .map_err(|_| PreviewError::Runtime {
                message: "length exceeds Int range".to_string(),
            });
    }

    if let Some(inner) = code
        .strip_prefix("&(")
        .and_then(|value| value.strip_suffix(')'))
    {
        return eval_preview_expr_with_functions(&AxRustExpr::new(inner), scope, env, functions);
    }
    if let Some(args) = parse_preview_call_args(code, "__ax_add") {
        if args.len() != 2 {
            return Err(PreviewError::Runtime {
                message: "invalid lowered addition".to_string(),
            });
        }
        let left =
            eval_preview_expr_with_functions(&AxRustExpr::new(&args[0]), scope, env, functions)?;
        let right =
            eval_preview_expr_with_functions(&AxRustExpr::new(&args[1]), scope, env, functions)?;
        return axonyx_core::ax_lowering::add_values(left, right).map_err(|error| {
            PreviewError::Runtime {
                message: error.to_string(),
            }
        });
    }

    if code == "true" {
        return Ok(AxValue::Bool(true));
    }

    if code == "false" {
        return Ok(AxValue::Bool(false));
    }

    if let Ok(value) = code.parse::<i64>() {
        return Ok(AxValue::Number(value));
    }
    if let Some(value) = code.strip_suffix("_f64") {
        if let Ok(value) = value.parse::<f64>() {
            if let Some(value) = AxFloat::new(value) {
                return Ok(AxValue::Float(value));
            }
        }
    }

    if let Some(key) = parse_preview_env_call(code, "public") {
        return Ok(AxValue::String(env.public(&key)?));
    }

    if let Some(key) = parse_preview_env_call(code, "secret") {
        return Ok(AxValue::String(env.secret(&key)?));
    }

    if let Some(key) = parse_preview_env_call(code, "value") {
        return Ok(AxValue::String(env.value(&key)?));
    }

    if let Some(args) = parse_preview_call_args(code, "list") {
        let items = args
            .iter()
            .map(|arg| {
                eval_preview_expr_with_functions(&AxRustExpr::new(arg), scope, env, functions)
            })
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(AxValue::List(items));
    }

    if let Some(args) = parse_preview_vec_args(code) {
        let items = args
            .iter()
            .map(|arg| {
                eval_preview_expr_with_functions(&AxRustExpr::new(arg), scope, env, functions)
            })
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(AxValue::List(items));
    }

    if let Some(fields) = parse_preview_json_object(code) {
        let fields = fields
            .into_iter()
            .map(|(key, value)| {
                eval_preview_expr_with_functions(&AxRustExpr::new(value), scope, env, functions)
                    .map(|value| (key, value))
            })
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        return Ok(AxValue::Record(fields));
    }

    if let Some(args) = parse_preview_call_args(code, "contains") {
        if args.len() != 2 {
            return Err(PreviewError::Runtime {
                message: "contains(list, value) expects exactly two arguments".to_string(),
            });
        }
        let options =
            eval_preview_expr_with_functions(&AxRustExpr::new(&args[0]), scope, env, functions)?;
        let needle =
            eval_preview_expr_with_functions(&AxRustExpr::new(&args[1]), scope, env, functions)?;
        let AxValue::List(items) = options else {
            return Ok(AxValue::Bool(false));
        };
        return Ok(AxValue::Bool(items.iter().any(|item| item == &needle)));
    }

    for name in ["Login.accountKey", "Login::accountKey"] {
        if let Some(args) = parse_preview_call_args(code, name) {
            let [email] = args.as_slice() else {
                return Err(PreviewError::Runtime {
                    message: "Login.accountKey expects one String argument".to_string(),
                });
            };
            let value =
                eval_preview_expr_with_functions(&AxRustExpr::new(email), scope, env, functions)?;
            let AxValue::String(email) = value else {
                return Err(PreviewError::Runtime {
                    message: "Login.accountKey expects one String argument".to_string(),
                });
            };
            return Ok(AxValue::String(login_throttle::account_key(&email)));
        }
    }

    for (name, predicate) in [
        ("Validate.email", validation::email as fn(&str) -> bool),
        ("Validate::email", validation::email as fn(&str) -> bool),
        (
            "Validate::password",
            validation::password as fn(&str) -> bool,
        ),
        (
            "Validate.password",
            validation::password as fn(&str) -> bool,
        ),
    ] {
        if let Some(args) = parse_preview_call_args(code, name) {
            let [arg] = args.as_slice() else {
                return Err(PreviewError::Runtime {
                    message: "Validation expects one String argument".to_string(),
                });
            };
            let value =
                eval_preview_expr_with_functions(&AxRustExpr::new(arg), scope, env, functions)?;
            let AxValue::String(value) = value else {
                return Err(PreviewError::Runtime {
                    message: "Validation expects one String argument".to_string(),
                });
            };
            return Ok(AxValue::Bool(predicate(&value)));
        }
    }

    if let Some(args) = parse_preview_call_args(code, "invalid") {
        let [fields] = args.as_slice() else {
            return Err(PreviewError::Runtime {
                message: "invalid(fields) expects exactly one argument".to_string(),
            });
        };
        let fields =
            eval_preview_expr_with_functions(&AxRustExpr::new(fields), scope, env, functions)?;
        return Ok(AxValue::record([
            ("error", AxValue::String("invalid_input".to_string())),
            ("message", AxValue::String("Invalid input.".to_string())),
            ("fields", fields),
        ]));
    }

    if let Some(args) = parse_preview_call_args(code, "error") {
        if args.len() != 1 {
            return Err(PreviewError::Runtime {
                message: "error(message) expects exactly one argument".to_string(),
            });
        }
        let message =
            eval_preview_expr_with_functions(&AxRustExpr::new(&args[0]), scope, env, functions)?;
        return Ok(AxValue::record([("error", message)]));
    }

    if let Some(value) = lookup_preview_scope(scope, code) {
        return Ok(value);
    }

    if let Some((name, args)) = parse_preview_named_call(code) {
        if let Some(function) = functions.get(&name) {
            let args = args
                .iter()
                .map(|arg| {
                    eval_preview_expr_with_functions(&AxRustExpr::new(arg), scope, env, functions)
                })
                .collect::<Result<Vec<_>, _>>()?;
            return execute_preview_function(function, &args, scope, env, functions);
        }
    }

    Err(PreviewError::Runtime {
        message: format!("preview loader expression `{code}` is not supported yet"),
    })
}

fn preview_scoped_member_base(expr: &syn::Expr, scope: &BTreeMap<String, AxValue>) -> bool {
    match expr {
        syn::Expr::Path(path) => path
            .path
            .get_ident()
            .is_some_and(|name| scope.contains_key(&name.to_string())),
        syn::Expr::Field(field) => preview_scoped_member_base(&field.base, scope),
        syn::Expr::Index(index) => preview_scoped_member_base(&index.expr, scope),
        syn::Expr::Paren(paren) => preview_scoped_member_base(&paren.expr, scope),
        _ => false,
    }
}

fn preview_rust_expr_source(expr: &syn::Expr) -> String {
    use quote::ToTokens;
    use syn::parse::Parser;
    match expr {
        syn::Expr::Path(path) if path.qself.is_none() => path
            .path
            .segments
            .iter()
            .map(|segment| segment.ident.to_string())
            .collect::<Vec<_>>()
            .join("::"),
        syn::Expr::Field(field) => format!(
            "{}.{}",
            preview_rust_expr_source(&field.base),
            field.member.to_token_stream()
        ),
        syn::Expr::Call(call) => format!(
            "{}({})",
            preview_rust_expr_source(&call.func),
            call.args
                .iter()
                .map(preview_rust_expr_source)
                .collect::<Vec<_>>()
                .join(",")
        ),
        syn::Expr::MethodCall(call) => format!(
            "{}.{}{}({})",
            preview_rust_expr_source(&call.receiver),
            call.method,
            call.turbofish
                .as_ref()
                .map(|args| args.to_token_stream().to_string())
                .unwrap_or_default(),
            call.args
                .iter()
                .map(preview_rust_expr_source)
                .collect::<Vec<_>>()
                .join(",")
        ),
        syn::Expr::Try(expr) => format!("{}?", preview_rust_expr_source(&expr.expr)),
        syn::Expr::Paren(paren) => format!("({})", preview_rust_expr_source(&paren.expr)),
        syn::Expr::Reference(reference) => {
            format!("&({})", preview_rust_expr_source(&reference.expr))
        }
        syn::Expr::Macro(mac) if mac.mac.path.is_ident("vec") => {
            match syn::punctuated::Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated
                .parse2(mac.mac.tokens.clone())
            {
                Ok(items) => format!(
                    "vec![{}]",
                    items
                        .iter()
                        .map(preview_rust_expr_source)
                        .collect::<Vec<_>>()
                        .join(",")
                ),
                Err(_) => expr.to_token_stream().to_string(),
            }
        }
        _ => expr.to_token_stream().to_string(),
    }
}

fn eval_preview_binary(
    binary: &syn::ExprBinary,
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
    functions: &BTreeMap<String, AxFunctionPlan>,
) -> Result<AxValue, PreviewError> {
    let invalid = || PreviewError::Runtime {
        message: "unsupported preview binary operator or operand types".to_string(),
    };
    let eval = |expr: &syn::Expr| {
        eval_preview_expr_with_functions(
            &AxRustExpr::new(preview_rust_expr_source(expr)),
            scope,
            env,
            functions,
        )
    };
    let left = eval(&binary.left)?;
    if matches!(binary.op, syn::BinOp::And(_) | syn::BinOp::Or(_)) {
        let AxValue::Bool(left) = left else {
            return Err(invalid());
        };
        if (matches!(binary.op, syn::BinOp::And(_)) && !left)
            || (matches!(binary.op, syn::BinOp::Or(_)) && left)
        {
            return Ok(AxValue::Bool(left));
        }
        let AxValue::Bool(right) = eval(&binary.right)? else {
            return Err(invalid());
        };
        return Ok(AxValue::Bool(right));
    }
    let right = eval(&binary.right)?;
    let result = match binary.op {
        syn::BinOp::Eq(_) => left == right,
        syn::BinOp::Ne(_) => left != right,
        syn::BinOp::Lt(_) | syn::BinOp::Le(_) | syn::BinOp::Gt(_) | syn::BinOp::Ge(_) => {
            let ordering = match (&left, &right) {
                (AxValue::String(a), AxValue::String(b)) => Some(a.cmp(b)),
                (AxValue::Number(a), AxValue::Number(b)) => Some(a.cmp(b)),
                (AxValue::Float(a), AxValue::Float(b)) => a.get().partial_cmp(&b.get()),
                _ => return Err(invalid()),
            }
            .ok_or_else(invalid)?;
            match binary.op {
                syn::BinOp::Lt(_) => ordering.is_lt(),
                syn::BinOp::Le(_) => ordering.is_le(),
                syn::BinOp::Gt(_) => ordering.is_gt(),
                syn::BinOp::Ge(_) => ordering.is_ge(),
                _ => unreachable!(),
            }
        }
        _ => return Err(invalid()),
    };
    Ok(AxValue::Bool(result))
}

fn eval_preview_revalidation_target_with_functions(
    expr: &AxRustExpr,
    literal: bool,
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
    functions: &BTreeMap<String, AxFunctionPlan>,
) -> Result<String, PreviewError> {
    let code = expr.code.trim();
    if literal && is_preview_identifier(code) {
        return Ok(code.to_string());
    }

    Ok(eval_preview_expr_with_functions(expr, scope, env, functions)?.as_string())
}

fn push_preview_auto_invalidation(
    invalidations: &mut Vec<AxPreviewInvalidation>,
    target: impl Into<String>,
) {
    let invalidation = AxPreviewInvalidation::new(target);
    if invalidations
        .iter()
        .any(|existing| existing.query_key == invalidation.query_key)
    {
        return;
    }
    invalidations.push(invalidation);
}

fn push_preview_explicit_invalidation(
    invalidations: &mut Vec<AxPreviewInvalidation>,
    target: impl Into<String>,
) {
    let invalidation = AxPreviewInvalidation::new(target);
    if let Some(existing) = invalidations
        .iter_mut()
        .find(|existing| existing.query_key == invalidation.query_key)
    {
        *existing = invalidation;
        return;
    }
    invalidations.push(invalidation);
}

fn is_preview_identifier(code: &str) -> bool {
    let mut chars = code.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

fn lookup_preview_scope(scope: &BTreeMap<String, AxValue>, code: &str) -> Option<AxValue> {
    let mut parts = code.split('.').map(str::trim);
    let first = parts.next()?;
    let mut value = scope.get(first)?.clone();

    for part in parts {
        let AxValue::Record(fields) = value else {
            return None;
        };
        value = fields.get(part)?.clone();
    }

    Some(value)
}

fn parse_preview_string(code: &str) -> Option<String> {
    if let Some(value) = code.strip_suffix(".to_string()") {
        return parse_preview_string(value.trim());
    }

    if code.starts_with('"') {
        return syn::parse_str::<syn::LitStr>(code)
            .ok()
            .map(|literal| literal.value());
    }
    if code.starts_with('\'') && code.ends_with('\'') && code.len() >= 2 {
        return Some(code[1..code.len() - 1].to_string());
    }

    None
}

fn parse_preview_env_call(code: &str, namespace: &str) -> Option<String> {
    let prefix = format!("runtime.env().{namespace}(\"");
    let suffix = "\")?";
    let key = code.strip_prefix(&prefix)?.strip_suffix(suffix)?;
    Some(key.to_string())
}

fn sample_preview_collection_items(collection: &str) -> Vec<AxValue> {
    match collection {
        "posts" => vec![
            AxValue::record([
                ("id", AxValue::from("1")),
                ("title", AxValue::from("Hello Axonyx")),
                (
                    "excerpt",
                    AxValue::from("A fast page rendered from .ax with almost no JavaScript."),
                ),
                ("slug", AxValue::from("hello-axonyx")),
                ("status", AxValue::from("published")),
                ("created_at", AxValue::from("2026-04-18")),
            ]),
            AxValue::record([
                ("id", AxValue::from("2")),
                ("title", AxValue::from("Docs Without Bloat")),
                (
                    "excerpt",
                    AxValue::from("Author docs pages directly and keep the runtime tiny."),
                ),
                ("slug", AxValue::from("docs-without-bloat")),
                ("status", AxValue::from("published")),
                ("created_at", AxValue::from("2026-04-17")),
            ]),
            AxValue::record([
                ("id", AxValue::from("3")),
                ("title", AxValue::from("Draft Preview")),
                (
                    "excerpt",
                    AxValue::from("A hidden draft entry to prove where filters work."),
                ),
                ("slug", AxValue::from("draft-preview")),
                ("status", AxValue::from("draft")),
                ("created_at", AxValue::from("2026-04-16")),
            ]),
        ],
        "users" => vec![
            AxValue::record([
                ("id", AxValue::from("1")),
                ("name", AxValue::from("Ana")),
                ("role", AxValue::from("editor")),
            ]),
            AxValue::record([
                ("id", AxValue::from("2")),
                ("name", AxValue::from("Luka")),
                ("role", AxValue::from("author")),
            ]),
        ],
        other => vec![
            AxValue::record([
                ("id", AxValue::from("1")),
                ("title", AxValue::from(format!("{other} item 1"))),
                (
                    "excerpt",
                    AxValue::from("Preview data is coming from Axonyx runtime samples."),
                ),
            ]),
            AxValue::record([
                ("id", AxValue::from("2")),
                ("title", AxValue::from(format!("{other} item 2"))),
                (
                    "excerpt",
                    AxValue::from("Connect a real adapter later without changing page syntax."),
                ),
            ]),
        ],
    }
}

#[derive(Debug, Clone)]
enum PreparedPreviewTransactionOperation {
    Insert {
        collection: String,
        fields: BTreeMap<String, AxValue>,
    },
    Update {
        collection: String,
        fields: BTreeMap<String, AxValue>,
        filters: Vec<PreviewFilter>,
    },
    Delete {
        collection: String,
        filters: Vec<PreviewFilter>,
    },
}

fn execute_preview_transaction(
    operations: &[AxTransactionOperationPlan],
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
    runtime: Option<&dyn backend::AxBackendRuntime>,
    store: &mut AxPreviewStore,
    functions: &BTreeMap<String, AxFunctionPlan>,
) -> Result<(), PreviewError> {
    if operations.is_empty() {
        return Err(PreviewError::Runtime {
            message: "transaction requires at least one database operation".to_string(),
        });
    }

    let prepared = operations
        .iter()
        .map(|operation| prepare_preview_transaction_operation(operation, scope, env, functions))
        .collect::<Result<Vec<_>, PreviewError>>()?;

    if let Some(runtime) = runtime {
        runtime.transaction(&backend::AxTransactionRequest {
            operations: prepared
                .iter()
                .map(preview_transaction_runtime_operation)
                .collect(),
        })?;
        return Ok(());
    }

    let mut pending = store.clone();
    for operation in &prepared {
        apply_preview_transaction_operation(operation, &mut pending);
    }
    *store = pending;
    Ok(())
}

fn prepare_preview_transaction_operation(
    operation: &AxTransactionOperationPlan,
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
    functions: &BTreeMap<String, AxFunctionPlan>,
) -> Result<PreparedPreviewTransactionOperation, PreviewError> {
    Ok(match operation {
        AxTransactionOperationPlan::Insert { collection, fields } => {
            PreparedPreviewTransactionOperation::Insert {
                collection: collection.clone(),
                fields: eval_preview_fields_with_functions(fields, scope, env, functions)?,
            }
        }
        AxTransactionOperationPlan::Update {
            collection,
            fields,
            filters,
        } => PreparedPreviewTransactionOperation::Update {
            collection: collection.clone(),
            fields: eval_preview_fields_with_functions(fields, scope, env, functions)?,
            filters: eval_preview_filters_with_functions(filters, scope, env, functions)?,
        },
        AxTransactionOperationPlan::Delete {
            collection,
            filters,
        } => PreparedPreviewTransactionOperation::Delete {
            collection: collection.clone(),
            filters: eval_preview_filters_with_functions(filters, scope, env, functions)?,
        },
    })
}

fn preview_transaction_runtime_operation(
    operation: &PreparedPreviewTransactionOperation,
) -> backend::AxTransactionOperation {
    match operation {
        PreparedPreviewTransactionOperation::Insert { collection, fields } => {
            backend::AxTransactionOperation::Insert(backend::AxInsertRequest {
                collection: collection.clone(),
                fields: preview_fields_to_json(fields),
            })
        }
        PreparedPreviewTransactionOperation::Update {
            collection,
            fields,
            filters,
        } => backend::AxTransactionOperation::Update(backend::AxUpdateRequest {
            collection: collection.clone(),
            fields: preview_fields_to_json(fields),
            filters: preview_filters_to_runtime(filters),
        }),
        PreparedPreviewTransactionOperation::Delete {
            collection,
            filters,
        } => backend::AxTransactionOperation::Delete(backend::AxDeleteRequest {
            collection: collection.clone(),
            filters: preview_filters_to_runtime(filters),
        }),
    }
}

fn preview_fields_to_json(
    fields: &BTreeMap<String, AxValue>,
) -> BTreeMap<String, serde_json::Value> {
    fields
        .iter()
        .map(|(key, value)| (key.clone(), preview_value_to_json(value)))
        .collect()
}

fn preview_filters_to_runtime(filters: &[PreviewFilter]) -> Vec<backend::AxQueryFilterRequest> {
    filters
        .iter()
        .map(|filter| backend::AxQueryFilterRequest {
            field: filter.field.clone(),
            op: preview_filter_op_to_runtime(filter.op),
            value: preview_value_to_json(&filter.value),
        })
        .collect()
}

fn apply_preview_transaction_operation(
    operation: &PreparedPreviewTransactionOperation,
    store: &mut AxPreviewStore,
) {
    match operation {
        PreparedPreviewTransactionOperation::Insert { collection, fields } => {
            let mut record = fields.clone();
            assign_preview_id(&mut record, store.collection_items(collection).len());
            store
                .ensure_collection(collection)
                .push(AxValue::Record(record));
        }
        PreparedPreviewTransactionOperation::Update {
            collection,
            fields,
            filters,
        } => {
            for item in store.ensure_collection(collection).iter_mut() {
                if preview_record_matches_all(item, filters) {
                    apply_preview_fields(item, fields);
                }
            }
        }
        PreparedPreviewTransactionOperation::Delete {
            collection,
            filters,
        } => {
            store
                .ensure_collection(collection)
                .retain(|item| !preview_record_matches_all(item, filters));
        }
    }
}

fn preview_transaction_collection(operation: &AxTransactionOperationPlan) -> &str {
    match operation {
        AxTransactionOperationPlan::Insert { collection, .. }
        | AxTransactionOperationPlan::Update { collection, .. }
        | AxTransactionOperationPlan::Delete { collection, .. } => collection,
    }
}

fn eval_preview_fields(
    fields: &[axonyx_core::ax_backend_lowering_prelude::AxAssignmentPlan],
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
) -> Result<BTreeMap<String, AxValue>, PreviewError> {
    let functions = BTreeMap::new();
    eval_preview_fields_with_functions(fields, scope, env, &functions)
}

fn eval_preview_fields_with_functions(
    fields: &[axonyx_core::ax_backend_lowering_prelude::AxAssignmentPlan],
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
    functions: &BTreeMap<String, AxFunctionPlan>,
) -> Result<BTreeMap<String, AxValue>, PreviewError> {
    let mut map = BTreeMap::new();

    for field in fields {
        map.insert(
            field.name.clone(),
            eval_preview_expr_with_functions(&field.value, scope, env, functions)?,
        );
    }

    Ok(map)
}

fn eval_preview_filters(
    filters: &[axonyx_core::ax_backend_lowering_prelude::AxQueryFilterPlan],
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
) -> Result<Vec<PreviewFilter>, PreviewError> {
    let functions = BTreeMap::new();
    eval_preview_filters_with_functions(filters, scope, env, &functions)
}

fn eval_preview_filters_with_functions(
    filters: &[axonyx_core::ax_backend_lowering_prelude::AxQueryFilterPlan],
    scope: &BTreeMap<String, AxValue>,
    env: &backend::AxEnv,
    functions: &BTreeMap<String, AxFunctionPlan>,
) -> Result<Vec<PreviewFilter>, PreviewError> {
    filters
        .iter()
        .map(|filter| {
            Ok(PreviewFilter {
                field: filter.field.clone(),
                op: filter.op,
                value: eval_preview_expr_with_functions(&filter.value, scope, env, functions)?,
            })
        })
        .collect()
}

fn build_preview_input_record(
    fields: &[axonyx_core::ax_backend_lowering_prelude::AxFieldPlan],
    input_fields: &BTreeMap<String, String>,
    request: Option<&server::AxHttpRequest>,
    type_context: &AxDataContext,
) -> Result<AxValue, PreviewError> {
    let mut record = BTreeMap::new();
    for field in fields {
        if !field.optional
            && field.default.is_none()
            && type_context.record(&field.rust_ty).is_some()
        {
            let value = input::decode_record(
                request,
                input_fields.get(&field.name).map(String::as_str),
                &field.name,
                &field.rust_ty,
                type_context,
            )?;
            record.insert(field.name.clone(), preview_record_json_to_value(value));
            continue;
        }
        if field.rust_ty == "AxIncomingFile" {
            if request
                .and_then(|request| request.incoming_file(&field.name))
                .is_none()
            {
                return Err(backend::AxRuntimeError::invalid_input(&field.name).into());
            }
            continue;
        }
        let value = input_fields
            .get(&field.name)
            .cloned()
            .or_else(|| request.and_then(|request| request.form_value(&field.name)))
            .or_else(|| request.and_then(|request| request.json_field_string(&field.name)));
        let Some(value) = value else {
            if let Some(default) = &field.default {
                record.insert(
                    field.name.clone(),
                    coerce_preview_default_input_value(&field.name, &field.rust_ty, default)?,
                );
                continue;
            }
            if field.optional {
                record.insert(field.name.clone(), AxValue::Null);
                continue;
            }
            if field.rust_ty == "bool" {
                record.insert(field.name.clone(), AxValue::Bool(false));
                continue;
            }
            return Err(backend::AxRuntimeError::invalid_input(&field.name).into());
        };
        record.insert(
            field.name.clone(),
            coerce_preview_input_value(&field.name, &field.rust_ty, value).map_err(|_| {
                PreviewError::InvalidInput {
                    field: field.name.clone(),
                }
            })?,
        );
    }
    Ok(AxValue::Record(record))
}

fn build_preview_loader_input_record(
    fields: &[axonyx_core::ax_backend_lowering_prelude::AxFieldPlan],
    args: &[AxValue],
) -> Result<AxValue, PreviewError> {
    let mut record = BTreeMap::new();
    for (index, field) in fields.iter().enumerate() {
        let Some(value) = args.get(index).cloned() else {
            if let Some(default) = &field.default {
                record.insert(
                    field.name.clone(),
                    coerce_preview_default_input_value(&field.name, &field.rust_ty, default)?,
                );
                continue;
            }
            if field.optional {
                record.insert(field.name.clone(), AxValue::Null);
                continue;
            }
            if field.rust_ty == "bool" {
                record.insert(field.name.clone(), AxValue::Bool(false));
                continue;
            }
            return Err(PreviewError::Runtime {
                message: format!("missing required loader input `{}`", field.name),
            });
        };
        record.insert(
            field.name.clone(),
            coerce_preview_loader_input_value(&field.name, &field.rust_ty, value)?,
        );
    }
    Ok(AxValue::Record(record))
}

fn build_preview_route_input_record(
    fields: &[axonyx_core::ax_backend_lowering_prelude::AxFieldPlan],
    request: &server::AxHttpRequest,
    type_context: &AxDataContext,
) -> Result<AxValue, PreviewError> {
    build_preview_input_record(fields, &BTreeMap::new(), Some(request), type_context)
}

fn coerce_preview_loader_input_value(
    field_name: &str,
    rust_ty: &str,
    value: AxValue,
) -> Result<AxValue, PreviewError> {
    match (rust_ty, value) {
        ("String", AxValue::String(value)) => Ok(AxValue::String(value)),
        ("String", value @ (AxValue::Number(_) | AxValue::Float(_) | AxValue::Bool(_))) => {
            Ok(AxValue::String(value.as_string()))
        }
        ("bool", AxValue::Bool(value)) => Ok(AxValue::Bool(value)),
        ("i64" | "u64", AxValue::Number(value)) => Ok(AxValue::Number(value)),
        ("f64", AxValue::Number(value)) => Ok(AxValue::Float(
            AxFloat::new(value as f64).expect("i64 is always a finite f64"),
        )),
        ("f64", AxValue::Float(value)) => Ok(AxValue::Float(value)),
        (_, AxValue::Null) => Ok(AxValue::Null),
        (_, value) => Err(PreviewError::Runtime {
            message: format!(
                "loader input `{field_name}` expected {rust_ty} but received {}",
                preview_value_type_name(&value)
            ),
        }),
    }
}

fn coerce_preview_function_input_value(
    field: &AxFieldPlan,
    value: AxValue,
) -> Result<AxValue, PreviewError> {
    match (field.rust_ty.as_str(), value) {
        ("String", AxValue::String(value)) => Ok(AxValue::String(value)),
        ("String", value @ (AxValue::Number(_) | AxValue::Float(_) | AxValue::Bool(_))) => {
            Ok(AxValue::String(value.as_string()))
        }
        ("bool", AxValue::Bool(value)) => Ok(AxValue::Bool(value)),
        ("i64" | "u64", AxValue::Number(value)) => Ok(AxValue::Number(value)),
        ("f64", AxValue::Number(value)) => Ok(AxValue::Float(
            AxFloat::new(value as f64).expect("i64 is always a finite f64"),
        )),
        ("f64", AxValue::Float(value)) => Ok(AxValue::Float(value)),
        (_, AxValue::Null) if field.optional => Ok(AxValue::Null),
        (_, value) => Err(PreviewError::Runtime {
            message: format!(
                "function input `{}` expected {} but received {}",
                field.name,
                field.rust_ty,
                preview_value_type_name(&value)
            ),
        }),
    }
}

fn coerce_preview_default_input_value(
    field_name: &str,
    rust_ty: &str,
    default: &AxRustExpr,
) -> Result<AxValue, PreviewError> {
    let empty_scope = BTreeMap::new();
    let env = backend::AxEnv::from_env();
    let value = eval_preview_expr(default, &empty_scope, &env)?;
    match (rust_ty, value) {
        ("bool", AxValue::Bool(value)) => Ok(AxValue::Bool(value)),
        ("i64" | "u64", AxValue::Number(value)) => Ok(AxValue::Number(value)),
        ("f64", AxValue::Number(value)) => Ok(AxValue::Float(
            AxFloat::new(value as f64).expect("i64 is always a finite f64"),
        )),
        ("f64", AxValue::Float(value)) => Ok(AxValue::Float(value)),
        ("String", AxValue::String(value)) => Ok(AxValue::String(value)),
        ("String", value) => Ok(AxValue::String(value.as_string())),
        (_, value) => Err(PreviewError::Runtime {
            message: format!(
                "default value for input `{field_name}` does not match expected {rust_ty}: got {}",
                preview_value_type_name(&value)
            ),
        }),
    }
}

fn coerce_preview_input_value(
    field_name: &str,
    rust_ty: &str,
    value: String,
) -> Result<AxValue, PreviewError> {
    match rust_ty {
        "bool" => Ok(AxValue::Bool(matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "on" | "yes"
        ))),
        "i64" => value
            .trim()
            .parse::<i64>()
            .map(AxValue::Number)
            .map_err(|_| PreviewError::Runtime {
                message: format!("input `{field_name}` expected i64 but received `{value}`"),
            }),
        "u64" => {
            let parsed = value
                .trim()
                .parse::<u64>()
                .map_err(|_| PreviewError::Runtime {
                    message: format!("input `{field_name}` expected u64 but received `{value}`"),
                })?;
            i64::try_from(parsed)
                .map(AxValue::Number)
                .map_err(|_| PreviewError::Runtime {
                    message: format!("input `{field_name}` exceeded Axonyx preview number range"),
                })
        }
        "f64" => value
            .trim()
            .parse::<f64>()
            .ok()
            .and_then(AxFloat::new)
            .map(AxValue::Float)
            .ok_or_else(|| PreviewError::Runtime {
                message: format!("input `{field_name}` expected finite f64 but received `{value}`"),
            }),
        _ => Ok(AxValue::String(value)),
    }
}

fn preview_value_type_name(value: &AxValue) -> &'static str {
    match value {
        AxValue::Null => "Null",
        AxValue::String(_) => "String",
        AxValue::Number(_) => "Number",
        AxValue::Float(_) => "Float",
        AxValue::Bool(_) => "Bool",
        AxValue::Record(_) => "Record",
        AxValue::List(_) => "List",
    }
}

fn preview_record_matches_all(item: &AxValue, filters: &[PreviewFilter]) -> bool {
    filters
        .iter()
        .all(|filter| preview_record_matches(item, &filter.field, filter.op, &filter.value))
}

fn apply_preview_fields(item: &mut AxValue, fields: &BTreeMap<String, AxValue>) {
    let AxValue::Record(record) = item else {
        return;
    };

    for (name, value) in fields {
        record.insert(name.clone(), value.clone());
    }
}

fn assign_preview_id(record: &mut BTreeMap<String, AxValue>, existing_len: usize) {
    if record.contains_key("id") {
        return;
    }

    record.insert(
        "id".to_string(),
        AxValue::String((existing_len + 1).to_string()),
    );
}

fn build_preview_query_record(query: &BTreeMap<String, String>) -> AxValue {
    AxValue::Record(
        query
            .iter()
            .map(|(key, value)| (key.clone(), AxValue::String(value.clone())))
            .collect(),
    )
}

fn build_preview_request_record(request: &server::AxHttpRequest) -> AxValue {
    let headers = request
        .headers
        .iter()
        .map(|(key, value)| {
            (
                normalize_preview_header_key(key),
                AxValue::String(value.clone()),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let cookies = request
        .header_value("Cookie")
        .map(parse_preview_cookie_fields)
        .unwrap_or_default();
    let form = parse_preview_form_fields(&request.body_text_lossy());
    let json = serde_json::from_slice::<serde_json::Value>(&request.body)
        .ok()
        .map(preview_json_to_value)
        .unwrap_or(AxValue::Null);

    AxValue::Record(BTreeMap::from([
        (
            "method".to_string(),
            AxValue::String(request.method.clone()),
        ),
        (
            "target".to_string(),
            AxValue::String(request.target.clone()),
        ),
        (
            "body".to_string(),
            AxValue::String(request.body_text_lossy()),
        ),
        ("headers".to_string(), AxValue::Record(headers)),
        ("cookies".to_string(), AxValue::Record(cookies)),
        ("form".to_string(), AxValue::Record(form)),
        ("json".to_string(), json),
    ]))
}

fn build_preview_auth_record(
    request: &server::AxHttpRequest,
    env: &backend::AxEnv,
    session: Option<&session::AxSession>,
) -> AxValue {
    let signed_session = env
        .secret("session_key")
        .ok()
        .and_then(|secret| server::AxAuth::signed_session(request, &secret).map(str::to_string))
        .unwrap_or_default();

    AxValue::Record(BTreeMap::from([
        (
            "bearer".to_string(),
            AxValue::String(
                server::AxAuth::bearer(request)
                    .unwrap_or_default()
                    .to_string(),
            ),
        ),
        (
            "session".to_string(),
            AxValue::String(
                server::AxAuth::session(request)
                    .unwrap_or_default()
                    .to_string(),
            ),
        ),
        ("signedSession".to_string(), AxValue::String(signed_session)),
        (
            "subject".to_string(),
            AxValue::String(
                session
                    .map(|session| session.subject.clone())
                    .unwrap_or_default(),
            ),
        ),
    ]))
}

fn parse_preview_cookie_fields(cookies: &str) -> BTreeMap<String, AxValue> {
    cookies
        .split(';')
        .filter_map(|pair| {
            let (key, value) = pair.trim().split_once('=')?;
            Some((
                key.trim().to_string(),
                AxValue::String(value.trim().to_string()),
            ))
        })
        .collect()
}

fn parse_preview_form_fields(body: &str) -> BTreeMap<String, AxValue> {
    body.split('&')
        .filter_map(|pair| {
            if pair.is_empty() {
                return None;
            }
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            Some((url_decode(key), AxValue::String(url_decode(value))))
        })
        .collect()
}

fn normalize_preview_header_key(key: &str) -> String {
    key.trim()
        .to_ascii_lowercase()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
        .collect()
}

fn preview_json_to_value(value: serde_json::Value) -> AxValue {
    match value {
        serde_json::Value::Null => AxValue::Null,
        serde_json::Value::Bool(value) => AxValue::Bool(value),
        serde_json::Value::Number(value) => value
            .as_i64()
            .map(AxValue::Number)
            .unwrap_or_else(|| AxValue::String(value.to_string())),
        serde_json::Value::String(value) => AxValue::String(value),
        serde_json::Value::Array(items) => {
            AxValue::List(items.into_iter().map(preview_json_to_value).collect())
        }
        serde_json::Value::Object(fields) => AxValue::Record(
            fields
                .into_iter()
                .map(|(key, value)| (key, preview_json_to_value(value)))
                .collect(),
        ),
    }
}

fn preview_record_json_to_value(value: serde_json::Value) -> AxValue {
    match value {
        serde_json::Value::Number(value) if value.is_f64() => AxValue::Float(
            AxFloat::new(value.as_f64().expect("JSON floating point number"))
                .expect("finite JSON number"),
        ),
        serde_json::Value::Array(items) => AxValue::List(
            items
                .into_iter()
                .map(preview_record_json_to_value)
                .collect(),
        ),
        serde_json::Value::Object(fields) => AxValue::Record(
            fields
                .into_iter()
                .map(|(name, value)| (name, preview_record_json_to_value(value)))
                .collect(),
        ),
        value => preview_json_to_value(value),
    }
}

fn build_preview_route_scope(
    request_target: &str,
    route_params: &BTreeMap<String, String>,
    query: &BTreeMap<String, String>,
) -> BTreeMap<String, AxValue> {
    let params = AxValue::Record(
        route_params
            .iter()
            .map(|(key, value)| (key.clone(), AxValue::String(value.clone())))
            .collect(),
    );
    let path = request_target
        .split(['?', '#'])
        .next()
        .filter(|path| !path.is_empty())
        .unwrap_or("/");
    let mut segments = path.split('/').filter(|segment| !segment.is_empty());
    let section = segments.next().unwrap_or_default();
    let subsection = segments.next().unwrap_or_default();

    BTreeMap::from([
        ("params".to_string(), params.clone()),
        ("query".to_string(), build_preview_query_record(query)),
        (
            "route".to_string(),
            AxValue::Record(BTreeMap::from([
                ("path".to_string(), AxValue::String(path.to_string())),
                ("section".to_string(), AxValue::String(section.to_string())),
                (
                    "subsection".to_string(),
                    AxValue::String(subsection.to_string()),
                ),
                ("params".to_string(), params),
            ])),
        ),
    ])
}

fn match_preview_route<'a>(
    routes: &'a [AxHandlerPlan],
    method: &str,
    request_path: &str,
) -> Option<PreviewRouteMatch<'a>> {
    let method = normalize_preview_method(method);
    let mut best_match = None;
    let mut best_score = None;

    for route in routes {
        let AxHandlerKind::Route {
            method: route_method,
            path,
            ..
        } = &route.kind
        else {
            continue;
        };

        if normalize_preview_method(route_method) != method {
            continue;
        }

        let Some((params, static_segments)) = match_preview_route_pattern(path, request_path)
        else {
            continue;
        };
        let score = (static_segments, usize::MAX - path_segments(path).len());

        if best_score.is_some_and(|current| current >= score) {
            continue;
        }

        best_score = Some(score);
        best_match = Some(PreviewRouteMatch {
            handler: route,
            params,
        });
    }

    best_match
}

fn match_preview_route_pattern(
    pattern: &str,
    request_path: &str,
) -> Option<(BTreeMap<String, AxValue>, usize)> {
    let pattern_segments = path_segments(pattern);
    let request_segments = path_segments(request_path);
    if pattern_segments.len() != request_segments.len() {
        return None;
    }

    let mut params = BTreeMap::new();
    let mut static_segments = 0;

    for (pattern_segment, request_segment) in pattern_segments.iter().zip(request_segments.iter()) {
        if let Some(param_name) = pattern_segment.strip_prefix(':') {
            if param_name.is_empty() {
                return None;
            }

            params.insert(
                param_name.to_string(),
                AxValue::String(request_segment.clone()),
            );
            continue;
        }

        if pattern_segment != request_segment {
            return None;
        }

        static_segments += 1;
    }

    Some((params, static_segments))
}

fn normalize_preview_request_path(request_target: &str) -> Result<String, PreviewError> {
    let raw_path = request_target
        .split(['?', '#'])
        .next()
        .unwrap_or("/")
        .trim();
    let raw_path = if raw_path.is_empty() { "/" } else { raw_path };
    let mut segments = Vec::new();

    for segment in raw_path.trim_start_matches('/').split('/') {
        if segment.is_empty() {
            continue;
        }
        if segment == "." || segment == ".." || segment.contains('\\') {
            return Err(PreviewError::Runtime {
                message: format!("invalid route path `{request_target}`"),
            });
        }
        segments.push(segment.to_string());
    }

    if segments.is_empty() {
        Ok("/".to_string())
    } else {
        Ok(format!("/{}", segments.join("/")))
    }
}

fn parse_preview_query_fields(request_target: &str) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    let Some((_, query)) = request_target.split_once('?') else {
        return fields;
    };
    let query = query.split('#').next().unwrap_or_default();

    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }

        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        fields.insert(url_decode(key), url_decode(value));
    }

    fields
}

fn path_segments(path: &str) -> Vec<String> {
    path.trim_start_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn render_preview_json_response(value: &AxValue) -> Result<AxPreviewHttpResponse, PreviewError> {
    let body = serde_json::to_vec(&preview_value_to_json(value)).map_err(|error| {
        PreviewError::Runtime {
            message: format!("failed to serialize preview JSON response: {error}"),
        }
    })?;

    Ok(AxPreviewHttpResponse {
        status: 200,
        content_type: "application/json; charset=utf-8".to_string(),
        headers: BTreeMap::new(),
        set_cookies: Vec::new(),
        body,
    })
}

fn preview_value_to_json(value: &AxValue) -> serde_json::Value {
    match value {
        AxValue::Null => serde_json::Value::Null,
        AxValue::String(value) => serde_json::Value::String(value.clone()),
        AxValue::Number(value) => serde_json::Value::Number((*value).into()),
        AxValue::Float(value) => serde_json::Number::from_f64(value.get())
            .map(serde_json::Value::Number)
            .expect("AxFloat always contains a finite value"),
        AxValue::Bool(value) => serde_json::Value::Bool(*value),
        AxValue::Record(fields) => serde_json::Value::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), preview_value_to_json(value)))
                .collect(),
        ),
        AxValue::List(items) => {
            serde_json::Value::Array(items.iter().map(preview_value_to_json).collect())
        }
    }
}

fn normalize_preview_method(method: &str) -> String {
    method.trim().to_ascii_uppercase()
}

fn url_decode(value: &str) -> String {
    server::url_decode(value)
}

fn url_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());

    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }

    out
}

fn compose_layout_with_page(
    mut layout: AxDocument,
    mut page: AxDocument,
    depth: usize,
) -> AxDocument {
    let page_name = page.page.name;
    let page_imports = page.imports;
    let mut page_body = page.page.body;
    if head_uses_bindings(&layout.head) || head_uses_bindings(&page.head) {
        page_body.extend(take_scoped_head(&mut page.head, depth as i64));
        page_body = vec![AxStatement::Component(
            AxComponent::new("Fragment").block(page_body),
        )];
    }

    if !inject_slot_statements(&mut layout.page.body, &page_body) {
        layout.page.body.extend(page_body);
    }

    layout.page.name = page_name;
    layout.imports.extend(page_imports);
    layout.head.merge(page.head);
    layout
}

fn head_uses_bindings(head: &AxHead) -> bool {
    head.title
        .iter()
        .chain(
            head.metas
                .iter()
                .chain(&head.links)
                .flat_map(|tag| tag.attrs.iter().map(|attr| &attr.value)),
        )
        .any(|expr| {
            !matches!(
                expr,
                AxExpr::String(_) | AxExpr::Number(_) | AxExpr::Float(_) | AxExpr::Bool(_)
            )
        })
}

fn inject_slot_statements(statements: &mut Vec<AxStatement>, page_body: &[AxStatement]) -> bool {
    let mut found_slot = false;
    let mut composed = Vec::with_capacity(statements.len() + page_body.len());

    for statement in statements.drain(..) {
        match statement {
            AxStatement::Component(component) if is_slot_component(&component) => {
                composed.extend(page_body.iter().cloned());
                found_slot = true;
            }
            AxStatement::Component(mut component) => {
                if let AxBody::Block(body) = &mut component.body {
                    found_slot |= inject_slot_statements(body, page_body);
                }
                composed.push(AxStatement::Component(component));
            }
            AxStatement::Each(mut each) => {
                found_slot |= inject_slot_statements(&mut each.body, page_body);
                found_slot |= inject_slot_statements(&mut each.empty_body, page_body);
                composed.push(AxStatement::Each(each));
            }
            AxStatement::If(mut if_block) => {
                found_slot |= inject_slot_statements(&mut if_block.body, page_body);
                found_slot |= inject_slot_statements(&mut if_block.else_body, page_body);
                composed.push(AxStatement::If(if_block));
            }
            AxStatement::Match(mut match_block) => {
                for case in &mut match_block.cases {
                    found_slot |= inject_slot_statements(&mut case.body, page_body);
                }
                if let Some(default_body) = &mut match_block.default_body {
                    found_slot |= inject_slot_statements(default_body, page_body);
                }
                composed.push(AxStatement::Match(match_block));
            }
            AxStatement::Pipeline(mut pipeline) => {
                found_slot |= inject_slot_pipeline(&mut pipeline, page_body);
                composed.push(AxStatement::Pipeline(pipeline));
            }
            other => composed.push(other),
        }
    }

    *statements = composed;
    found_slot
}

fn inject_slot_pipeline(pipeline: &mut AxPipeline, page_body: &[AxStatement]) -> bool {
    let mut found_slot = false;

    for stage in &mut pipeline.stages {
        if let AxPipelineStage::Component(component) = stage {
            if is_slot_component(component) {
                *component = AxComponent::new("Fragment").block(page_body.iter().cloned());
                found_slot = true;
                continue;
            }

            if let AxBody::Block(body) = &mut component.body {
                found_slot |= inject_slot_statements(body, page_body);
            }
        }
    }

    found_slot
}

fn is_slot_component(component: &AxComponent) -> bool {
    component.name == "Slot"
}

fn render_document_with_locale(head: &AxHead, root: &AxNode, locale: Option<&str>) -> String {
    String::from_utf8(render_preview_document_chunks(head, root, locale).concat())
        .expect("preview renderer only emits UTF-8 HTML")
}

fn render_preview_document_response(head: &AxHead, root: &AxNode) -> server::AxHttpResponse {
    server::AxHttpResponse::html_stream(200, render_preview_document_chunks(head, root, None))
}

fn render_preview_document_chunks(
    head: &AxHead,
    root: &AxNode,
    locale: Option<&str>,
) -> Vec<Vec<u8>> {
    let mut body = String::new();
    render_node(root, &mut body);
    let html_attrs = render_html_attrs(head, locale);
    let head = render_head_html(head);
    let behavior_script = if body.contains("data-ax-behavior=") {
        ax_behavior_script()
    } else {
        ""
    };
    let state_bridge_script = if body.contains("data-ax-signal=")
        || body.contains("data-ax-state-name=")
        || body.contains("data-ax-state-if-signal=")
        || body.contains("data-ax-state-match-signal=")
        || body.contains("data-ax-expression-protocol=")
        || body.contains("data-ax-each-signal=")
    {
        ax_state_bridge_script()
    } else {
        ""
    };
    let action_script = if body.contains("/__axonyx/action?") {
        ax_action_script()
    } else {
        ""
    };

    [
        format!(
            "<!DOCTYPE html><html{}><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><style>{}</style>",
            html_attrs,
            preview_styles()
        ),
        head,
        "</head><body>".to_string(),
        body,
        state_bridge_script.to_string(),
        action_script.to_string(),
        behavior_script.to_string(),
        "</body></html>".to_string(),
    ]
    .into_iter()
    .filter(|chunk| !chunk.is_empty())
    .map(String::into_bytes)
    .collect()
}

fn ax_behavior_script() -> &'static str {
    r##"<script data-ax-runtime="behavior">
(() => {
  if (window.__axonyxBehaviorRuntime) return;
  window.__axonyxBehaviorRuntime = true;

  const setExpanded = (trigger, expanded) => {
    trigger.setAttribute("aria-expanded", expanded ? "true" : "false");
  };

  const targetFor = (trigger) => {
    const selector = trigger.getAttribute("data-ax-behavior-target");
    if (!selector) return null;
    return document.querySelector(selector);
  };

  const initToggle = (trigger) => {
    const selector = trigger.getAttribute("data-ax-behavior-target");
    if (selector && selector.startsWith("#") && !trigger.hasAttribute("aria-controls")) {
      trigger.setAttribute("aria-controls", selector.slice(1));
    }
    const target = targetFor(trigger);
    if (target) setExpanded(trigger, !target.hidden);
  };

  const allowedThemes = new Set(["silver", "bronze", "gold"]);

  const applyTheme = (theme) => {
    const next = allowedThemes.has(theme) ? theme : "silver";
    document.documentElement.setAttribute("data-theme", next);
    return next;
  };

  const initTheme = (control) => {
    const storageKey = control.getAttribute("data-ax-theme-storage-key") || "axonyx-theme";
    const stored = window.localStorage ? window.localStorage.getItem(storageKey) : null;
    const current = document.documentElement.getAttribute("data-theme");
    const initial = applyTheme(stored || current || control.value || "silver");
    control.value = initial;
  };

  const init = () => {
    document.querySelectorAll('[data-ax-behavior="toggle"]').forEach(initToggle);
    document.querySelectorAll('[data-ax-behavior="theme"]').forEach(initTheme);
  };

  const toggleTarget = (trigger) => {
    const target = targetFor(trigger);
    if (!target) return;
    const nextHidden = !target.hidden;
    target.hidden = nextHidden;
    setExpanded(trigger, !nextHidden);
  };

  document.addEventListener("click", (event) => {
    const trigger = event.target.closest("[data-ax-behavior]");
    if (!trigger) return;
    const behavior = trigger.getAttribute("data-ax-behavior");
    if (behavior === "toggle") {
      toggleTarget(trigger);
    }
  });

  document.addEventListener("change", (event) => {
    const control = event.target.closest('[data-ax-behavior="theme"]');
    if (!control) return;
    const storageKey = control.getAttribute("data-ax-theme-storage-key") || "axonyx-theme";
    const next = applyTheme(control.value);
    if (window.localStorage) window.localStorage.setItem(storageKey, next);
  });

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init, { once: true });
  } else {
    init();
  }
})();
</script>"##
}

fn ax_action_script() -> &'static str {
    r##"<script data-ax-runtime="actions">
(() => {
  if (window.__axonyxActionRuntime) return;
  window.__axonyxActionRuntime = true;

  const isAxonyxActionForm = (form) => {
    if (!form || !form.action) return false;
    try {
      const url = new URL(form.action, window.location.href);
      return url.origin === window.location.origin && url.pathname === "/__axonyx/action";
    } catch (_error) {
      return false;
    }
  };

  const actionStatuses = (form) => Array.from(form.querySelectorAll(".ax-action-status[data-state]"));
  const showFieldErrors = (form, fields) => {
    form.querySelectorAll("[data-ax-field-error]").forEach((node) => {
      const name = node.getAttribute("data-ax-field-error");
      const message = fields && Object.prototype.hasOwnProperty.call(fields, name) ? fields[name] : "";
      node.textContent = typeof message === "string" ? message : "";
      node.setAttribute("aria-live", "polite");
    });
    Array.from(form.elements || []).forEach((control) => {
      if (control.hasAttribute("data-ax-validation-invalid")) {
        control.removeAttribute("aria-invalid");
        control.removeAttribute("data-ax-validation-invalid");
      }
      if (fields && Object.prototype.hasOwnProperty.call(fields, control.name) && typeof fields[control.name] === "string") {
        control.setAttribute("aria-invalid", "true");
        control.setAttribute("data-ax-validation-invalid", "true");
      }
    });
  };
  const actionProgress = (form) => Array.from(form.querySelectorAll("[data-ax-action-progress]"));
  const actionSubmitControls = (form) => Array.from(form.querySelectorAll(
    'button:not([type]), button[type="submit"], input[type="submit"], input[type="image"]'
  ));

  const setActionPending = (form, pending) => {
    if (pending) form.setAttribute("aria-busy", "true");
    else form.removeAttribute("aria-busy");
    actionSubmitControls(form).forEach((control) => {
      if (pending) {
        if (!control.hasAttribute("data-ax-disabled-before-pending")) {
          control.setAttribute(
            "data-ax-disabled-before-pending",
            control.disabled ? "true" : "false"
          );
        }
        control.disabled = true;
        return;
      }
      const previous = control.getAttribute("data-ax-disabled-before-pending");
      if (previous === null) return;
      control.disabled = previous === "true";
      control.removeAttribute("data-ax-disabled-before-pending");
    });
  };

  const syncActionStatus = (form) => {
    const current = form.getAttribute("data-ax-action-state") || "";
    actionStatuses(form).forEach((status) => {
      const active = current && status.getAttribute("data-state") === current;
      status.hidden = !active;
      status.setAttribute("aria-hidden", active ? "false" : "true");
      if (!status.hasAttribute("aria-live")) status.setAttribute("aria-live", "polite");
    });
  };

  const resetUploadProgress = (form) => {
    form.removeAttribute("data-ax-upload-state");
    form.removeAttribute("data-ax-upload-loaded");
    form.removeAttribute("data-ax-upload-total");
    form.removeAttribute("data-ax-upload-percent");
    actionProgress(form).forEach((progress) => {
      progress.value = 0;
      progress.hidden = true;
      progress.setAttribute("aria-hidden", "true");
      progress.setAttribute("aria-valuenow", "0");
    });
  };

  const updateUploadProgress = (form, state, loaded, total) => {
    const boundedLoaded = Math.max(0, Number(loaded) || 0);
    const boundedTotal = Math.max(0, Number(total) || 0);
    const percent = boundedTotal > 0
      ? Math.min(100, Math.round((boundedLoaded / boundedTotal) * 100))
      : 0;
    form.setAttribute("data-ax-upload-state", state);
    form.setAttribute("data-ax-upload-loaded", String(boundedLoaded));
    form.setAttribute("data-ax-upload-total", String(boundedTotal));
    form.setAttribute("data-ax-upload-percent", String(percent));
    actionProgress(form).forEach((progress) => {
      progress.value = percent;
      progress.hidden = false;
      progress.setAttribute("aria-hidden", "false");
      progress.setAttribute("aria-valuenow", String(percent));
    });
    window.dispatchEvent(new CustomEvent("axonyx:upload-progress", {
      detail: { form, state, loaded: boundedLoaded, total: boundedTotal, percent },
    }));
  };

  const setActionState = (form, state) => {
    form.setAttribute("data-ax-action-state", state);
    setActionPending(form, state === "pending");
    syncActionStatus(form);
    if (state !== "pending") {
      if (form.hasAttribute("data-ax-upload-state")) {
        form.setAttribute("data-ax-upload-state", state === "complete" ? "complete" : "error");
      }
      actionProgress(form).forEach((progress) => {
        progress.hidden = true;
        progress.setAttribute("aria-hidden", "true");
      });
    }
  };

  const initActionForms = () => {
    document.querySelectorAll("form").forEach((form) => {
      if (isAxonyxActionForm(form)) {
        syncActionStatus(form);
        resetUploadProgress(form);
      }
    });
  };

  const uploadWithProgress = (form, formData, headers) => new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest();
    xhr.open(form.method || "POST", form.action, true);
    Object.entries(headers).forEach(([name, value]) => xhr.setRequestHeader(name, value));
    xhr.upload.addEventListener("loadstart", () => {
      window.dispatchEvent(new CustomEvent("axonyx:upload-start", { detail: { form } }));
      updateUploadProgress(form, "uploading", 0, 0);
    });
    xhr.upload.addEventListener("progress", (event) => {
      updateUploadProgress(form, "uploading", event.loaded, event.lengthComputable ? event.total : 0);
    });
    xhr.upload.addEventListener("load", (event) => {
      updateUploadProgress(form, "processing", event.loaded, event.lengthComputable ? event.total : event.loaded);
      window.dispatchEvent(new CustomEvent("axonyx:upload-complete", {
        detail: { form, loaded: event.loaded, total: event.lengthComputable ? event.total : event.loaded },
      }));
    });
    xhr.onerror = () => reject(new Error("Axonyx upload failed"));
    xhr.onabort = () => reject(new DOMException("Axonyx upload aborted", "AbortError"));
    xhr.onload = () => resolve({
      status: xhr.status,
      ok: xhr.status >= 200 && xhr.status < 300,
      redirected: Boolean(xhr.responseURL && xhr.responseURL !== form.action),
      url: xhr.responseURL,
      headers: { get: (name) => xhr.getResponseHeader(name) },
      json: async () => JSON.parse(xhr.responseText),
    });
    xhr.send(formData);
  });

  const actionDestination = (payload) => {
    const redirect = typeof payload?.redirect === "string" && payload.redirect;
    try {
      const current = new URL(window.location.href);
      if (!redirect) return current;
      const target = new URL(redirect, current);
      if (payload.redirectFallback === true && target.origin === current.origin
          && target.pathname === current.pathname && !target.search && !target.hash) return current;
      return target;
    } catch (_error) {
      return null;
    }
  };

  const refreshDataBindings = async (payload, form, refreshes) => {
    if (!refreshes.length || typeof fetch !== "function") return false;
    const target = actionDestination(payload);
    if (!target || target.origin !== window.location.origin) return false;
    const routePath = target.pathname + target.search;
    const results = await Promise.all(refreshes.map(async (refresh) => {
      if (!refresh || typeof refresh.name !== "string" || !refresh.name) return false;
      const url = new URL("/__axonyx/data", window.location.href);
      url.searchParams.set("path", routePath);
      url.searchParams.set("name", refresh.name);
      try {
        const response = await fetch(url, {
          headers: {
            Accept: "application/ax-data+json",
            "X-Axonyx-State-Protocol": "ax-state/1",
            "X-Axonyx-Tab": getTabId(),
          },
          cache: "no-store",
        });
        const contentType = response.headers.get("content-type") || "";
        const data = contentType.includes("application/ax-data+json")
          ? await response.json()
          : { ok: false, status: response.status };
        const applied = applyDataRefresh(data);
        window.dispatchEvent(new CustomEvent("axonyx:data-refresh", {
          detail: { form, payload, refresh, data },
        }));
        return applied;
      } catch (error) {
        window.dispatchEvent(new CustomEvent("axonyx:data-refresh-error", {
          detail: { form, payload, refresh, error },
        }));
        return false;
      }
    }));
    return results.some(Boolean);
  };

  const applyDataRefresh = (data) => {
    if (!data?.ok || typeof data.html !== "string" || !data.html.trim()) return false;
    const template = document.createElement("template");
    template.innerHTML = data.html.trim();
    const nextRoot = template.content.querySelector('[data-ax-root="page"]');
    const currentRoot = document.querySelector('[data-ax-root="page"]');
    if (!nextRoot || !currentRoot) return false;
    currentRoot.replaceWith(nextRoot);
    initActionForms();
    window.dispatchEvent(new CustomEvent("axonyx:dom-refresh", {
      detail: { data },
    }));
    return true;
  };

  const applyPatchResponse = async (payload, form) => {
    const patches = Array.isArray(payload?.patches) ? payload.patches : [];
    const invalidations = Array.isArray(payload?.invalidations) ? payload.invalidations : [];
    const refreshes = Array.isArray(payload?.refreshes) ? payload.refreshes : [];
    const applyPatch = window.__axonyx?.state?.applyPatch;
    const canApplyPatches = typeof applyPatch === "function";
    if (canApplyPatches) patches.forEach((patch) => applyPatch(patch));
    if (invalidations.length || refreshes.length) {
      window.dispatchEvent(new CustomEvent("axonyx:query-refresh", {
        detail: { form, payload, invalidations, refreshes },
      }));
      invalidations.forEach((invalidation) => {
        window.dispatchEvent(new CustomEvent("axonyx:query-invalidate", {
          detail: { form, payload, invalidation, refreshes },
        }));
      });
    }
    const refreshed = await refreshDataBindings(payload, form, refreshes);
    window.dispatchEvent(new CustomEvent("axonyx:action-complete", {
      detail: { form, payload, patches, invalidations, refreshes },
    }));
    if (!refreshed && (patches.length === 0 || !canApplyPatches) && payload?.redirect) {
      if (payload.redirectFallback === true && actionDestination(payload)?.href === window.location.href) window.location.reload();
      else window.location.assign(payload.redirect);
    }
  };

  const getTabId = () => {
    const existing = window.__axonyx?.state?.tabId;
    if (existing) return existing;
    try {
      const key = "axonyx:tab-id";
      let value = window.sessionStorage && window.sessionStorage.getItem(key);
      if (!value) {
        value = "tab-" + Math.random().toString(36).slice(2) + Date.now().toString(36);
        if (window.sessionStorage) window.sessionStorage.setItem(key, value);
      }
      return value;
    } catch (_) {
      return "tab-" + Math.random().toString(36).slice(2);
    }
  };

  document.addEventListener("submit", async (event) => {
    const form = event.target;
    if (!(form instanceof HTMLFormElement) || !isAxonyxActionForm(form)) return;
    event.preventDefault();
    if (form.getAttribute("data-ax-action-state") === "pending") return;

    const formData = new FormData(form);
    if (!formData.has("__ax_patch")) formData.append("__ax_patch", "1");
    if (!formData.has("__ax_protocol")) formData.append("__ax_protocol", "ax-state/1");
    if (!formData.has("__ax_tab")) formData.append("__ax_tab", getTabId());
    const hasFile = Array.from(formData.values()).some((value) => value instanceof File);
    const body = hasFile ? formData : new URLSearchParams(formData);
    const contentHeaders = hasFile ? {} : {
      "Content-Type": "application/x-www-form-urlencoded;charset=UTF-8",
    };
    resetUploadProgress(form);
    showFieldErrors(form, null);
    setActionState(form, "pending");
    window.dispatchEvent(new CustomEvent("axonyx:action-start", {
      detail: { form },
    }));

    try {
      const requestHeaders = {
        Accept: "application/ax-patch+json",
        "X-Axonyx-State-Protocol": "ax-state/1",
        "X-Axonyx-Tab": getTabId(),
        ...contentHeaders,
      };
      const csrfResponse = await fetch("/__axonyx/csrf", { credentials: "same-origin", cache: "no-store", redirect: "error" });
      if (!csrfResponse.ok) throw new Error("CSRF proof could not be loaded");
      const csrfPayload = await csrfResponse.json();
      if (csrfPayload.token !== null && (typeof csrfPayload.token !== "string" || !/^axcsrf1\.[a-f0-9]{64}$/.test(csrfPayload.token))) throw new Error("Invalid CSRF proof response");
      if (typeof csrfPayload.token === "string") requestHeaders["X-Axonyx-CSRF"] = csrfPayload.token;
      const response = hasFile && !csrfPayload.token && typeof XMLHttpRequest === "function"
        ? await uploadWithProgress(form, formData, requestHeaders)
        : await fetch(form.action, {
            method: form.method || "POST",
            headers: requestHeaders,
            body,
            cache: "no-store",
            redirect: "error",
          });
      const contentType = response.headers.get("content-type") || "";
      if (contentType.includes("application/ax-patch+json")) {
        await applyPatchResponse(await response.json(), form);
        setActionState(form, "complete");
        return;
      }
      if (contentType.includes("application/ax-error+json")) {
        const payload = await response.json();
        const result = payload?.form;
        const target = new URL(form.action, window.location.href);
        const matchingResult = result?.version === 1 && result.action === target.searchParams.get("name") && result.route === (target.searchParams.get("path") || "/");
        showFieldErrors(form, result ? (matchingResult ? result.fields : null) : payload?.error?.value?.fields);
        setActionState(form, "error");
        window.dispatchEvent(new CustomEvent("axonyx:action-error", {
          detail: { form, payload, error: payload?.error },
        }));
        return;
      }
      if (!response.ok) throw new Error("Axonyx action request was rejected");
      if (response.redirected) {
        window.location.assign(response.url);
        return;
      }
      window.location.reload();
    } catch (error) {
      setActionState(form, "error");
      if (hasFile) {
        window.dispatchEvent(new CustomEvent("axonyx:upload-error", {
          detail: { form, error },
        }));
      }
      window.dispatchEvent(new CustomEvent("axonyx:action-error", {
        detail: { form, error },
      }));
    }
  });

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", initActionForms, { once: true });
  } else {
    initActionForms();
  }
})();
</script>"##
}

fn parse_preview_call_args(code: &str, name: &str) -> Option<Vec<String>> {
    let prefix = format!("{name}(");
    let inner = code.strip_prefix(&prefix)?.strip_suffix(')')?;
    if inner.trim().is_empty() {
        return Some(Vec::new());
    }

    Some(
        split_preview_args(inner)
            .into_iter()
            .map(str::to_string)
            .collect(),
    )
}

fn parse_preview_vec_args(code: &str) -> Option<Vec<String>> {
    let inner = code.strip_prefix("vec![")?.strip_suffix(']')?;
    if inner.trim().is_empty() {
        return Some(Vec::new());
    }

    Some(
        split_preview_args(inner)
            .into_iter()
            .map(str::to_string)
            .collect(),
    )
}

fn parse_preview_json_object(code: &str) -> Option<Vec<(String, String)>> {
    let inner = code.strip_prefix("json!({")?.strip_suffix("})")?;
    if inner.trim().is_empty() {
        return Some(Vec::new());
    }

    split_preview_args(inner)
        .into_iter()
        .map(|field| {
            let (key, value) = split_preview_object_field(field)?;
            Some((parse_preview_string(key.trim())?, value.trim().to_string()))
        })
        .collect()
}

fn split_preview_object_field(input: &str) -> Option<(&str, &str)> {
    let mut depth = 0usize;
    let mut in_string: Option<char> = None;

    for (index, ch) in input.char_indices() {
        match in_string {
            Some(quote) => {
                if ch == quote {
                    in_string = None;
                }
            }
            None => match ch {
                '"' | '\'' => in_string = Some(ch),
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth = depth.saturating_sub(1),
                ':' if depth == 0 => return Some((&input[..index], &input[index + 1..])),
                _ => {}
            },
        }
    }

    None
}

fn parse_preview_named_call(code: &str) -> Option<(String, Vec<String>)> {
    let open = code.find('(')?;
    let name = code[..open].trim();
    if !is_preview_identifier(name) || !code.ends_with(')') {
        return None;
    }
    let inner = &code[open + 1..code.len() - 1];
    let args = if inner.trim().is_empty() {
        Vec::new()
    } else {
        split_preview_args(inner)
            .into_iter()
            .map(str::to_string)
            .collect()
    };
    Some((name.to_string(), args))
}

fn split_preview_args(input: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    let mut in_string: Option<char> = None;

    for (index, ch) in input.char_indices() {
        match in_string {
            Some(quote) => {
                if ch == quote {
                    in_string = None;
                }
            }
            None => match ch {
                '"' | '\'' => in_string = Some(ch),
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => {
                    result.push(input[start..index].trim());
                    start = index + 1;
                }
                _ => {}
            },
        }
    }

    result.push(input[start..].trim());
    result
}

fn ax_state_bridge_script() -> &'static str {
    r##"<script data-ax-runtime="state-bridge">
(() => {
  if (window.__axonyxStateBridge) return;

  const state = new Map();
  const bindings = new Map();
  const types = new Map();
  const metadata = new Map();
  const metadataByName = new Map();
  const typeSchemas = new Map();
  const aliases = new Map();
  const readBindings = new Map();
  const subscribers = new Map();
  const conditions = new Map();
  const matches = new Map();
  const expressions = new Map();
  const expressionEntries = [];
  const eachBindings = new Map();
  const domCapabilities = new WeakMap();
  const validDomCapabilities = new WeakSet();
  const domCapabilityList = [];
  const storageCapabilities = new Map();
  const storageCapabilityKeys = new Map();
  const validStorageCapabilities = new WeakSet();
  const storageCapabilityList = [];
  const hydratedStorageSignals = new Set();
  const pendingStorageWrites = new Map();
  let storageManifestReady = false;
  let wasmExecutor;
  let wasmTextEncoder = typeof TextEncoder === "function" ? new TextEncoder() : undefined;
  let wasmTextDecoder = typeof TextDecoder === "function"
    ? new TextDecoder("utf-8", { fatal: true })
    : undefined;
  let executorMode = "js-fallback";

  const stateEventProtocol = "ax-state-event/1";
  const domCapabilityProtocol = "ax-dom-capability/1";
  const storageCapabilityProtocol = "ax-storage-capability/1";
  const storageValueProtocol = "ax-storage-value/1";
  const domWriteTargets = new Set(["value", "checked", "text"]);
  const expressionBooleanTargets = new Set([
    "disabled", "checked", "selected", "hidden", "required", "readonly", "multiple", "open",
  ]);
  const storageScopes = new Set(["local", "session"]);
  const maxStorageKeyBytes = 128;
  const maxStateEventSignalLength = 512;
  const maxStateEventStringBytes = 4096;
  const executorStats = {
    wasmOperations: 0,
    fallbackOperations: 0,
    rejectedEvents: 0,
    dedupedEvents: 0,
    registeredDomCapabilities: 0,
    appliedDomWrites: 0,
    rejectedDomCapabilities: 0,
    rejectedDomWrites: 0,
    registeredStorageCapabilities: 0,
    restoredStorageValues: 0,
    persistedStorageValues: 0,
    rejectedStorageCapabilities: 0,
    rejectedStorageReads: 0,
    rejectedStorageWrites: 0,
    queuedStorageWrites: 0,
    flushedStorageWrites: 0,
    expressionEvaluations: 0,
    rejectedExpressions: 0,
    reconciledEachLists: 0,
    rejectedEachLists: 0,
    eachRefreshesRequired: 0,
  };
  const localOperationCode = Object.freeze({ set: 0, add: 1, sub: 2, toggle: 3 });
  const stringLikeTypes = new Set(["String", "DateTime", "Date", "Time", "Uuid"]);
  const numericTypes = new Set(["Number", "Int", "Float"]);
  const rejectedClientTypes = new Set(["Never", "Void"]);
  const maxStateValueDepth = 32;
  const maxStateValueBytes = 64 * 1024;
  const valueFrameVersion = 1;

  const validDateValue = (value) => {
    const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(value);
    if (!match) return false;
    const year = Number(match[1]);
    const month = Number(match[2]);
    const day = Number(match[3]);
    if (year === 0 || month < 1 || month > 12) return false;
    const leap = year % 4 === 0 && (year % 100 !== 0 || year % 400 === 0);
    const maxDay = month === 2 ? (leap ? 29 : 28) : [4, 6, 9, 11].includes(month) ? 30 : 31;
    return day >= 1 && day <= maxDay;
  };

  const validTimeValue = (value) => {
    const match = /^(\d{2}):(\d{2}):(\d{2})(?:\.(\d{1,9}))?$/.exec(value);
    return !!match
      && Number(match[1]) <= 23
      && Number(match[2]) <= 59
      && Number(match[3]) <= 59;
  };

  const validDateTimeValue = (value) => {
    const match = /^(\d{4}-\d{2}-\d{2})T(.+)(Z|[+-]\d{2}:\d{2})$/.exec(value);
    if (!match || !validDateValue(match[1]) || !validTimeValue(match[2])) return false;
    if (match[3] === "Z") return true;
    return Number(match[3].slice(1, 3)) <= 23 && Number(match[3].slice(4, 6)) <= 59;
  };

  const validStringLikeValue = (value, type) => {
    if (typeof value !== "string") return false;
    if (type === "String") return true;
    if (type === "Date") return validDateValue(value);
    if (type === "Time") return validTimeValue(value);
    if (type === "DateTime") return validDateTimeValue(value);
    if (type === "Uuid") {
      return /^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$/.test(value);
    }
    return false;
  };

  const unwrapPublicType = (type) => {
    let current = String(type || "Unknown").replace(/\s+/g, "");
    while (current.startsWith("Public<") && current.endsWith(">")) {
      current = current.slice(7, -1);
    }
    return current;
  };

  const valueTypeCode = (type) => {
    type = unwrapPublicType(type);
    if (stringLikeTypes.has(type)) return 0;
    if (numericTypes.has(type)) return 1;
    if (type === "Bool") return 2;
    if (rejectedClientTypes.has(type)
      || type.startsWith("Secret<")
      || type.startsWith("Signal<")
      || type.startsWith("Resource<")) return undefined;
    return 3;
  };

  const operationsForType = (type) => {
    const code = valueTypeCode(type);
    if (code === 0 || code === 3) return new Set(["set"]);
    if (code === 1) return new Set(["set", "add", "sub"]);
    if (code === 2) return new Set(["set", "toggle"]);
    return undefined;
  };

  const genericType = (type, name) => {
    type = unwrapPublicType(type);
    const prefix = `${name}<`;
    if (!type.startsWith(prefix) || !type.endsWith(">")) return undefined;
    const source = type.slice(prefix.length, -1);
    const args = [];
    let depth = 0;
    let start = 0;
    for (let index = 0; index < source.length; index += 1) {
      if (source[index] === "<") depth += 1;
      else if (source[index] === ">") depth -= 1;
      else if (source[index] === "," && depth === 0) {
        args.push(source.slice(start, index));
        start = index + 1;
      }
      if (depth < 0) return undefined;
    }
    if (depth !== 0) return undefined;
    args.push(source.slice(start));
    return args.filter(Boolean);
  };

  const validateStateValueForType = (value, type, depth = 0) => {
    if (depth > maxStateValueDepth) return false;
    type = unwrapPublicType(type);
    if (type === "Unknown" || type === "Json") return !!encodeStateValue(value, type);
    if (stringLikeTypes.has(type)) return validStringLikeValue(value, type);
    if (type === "Number" || type === "Float") return typeof value === "number" && Number.isFinite(value);
    if (type === "Int") return typeof value === "number" && Number.isSafeInteger(value);
    if (type === "Bool") return typeof value === "boolean";
    if (type === "Bytes") {
      return (Array.isArray(value) || value instanceof Uint8Array)
        && Array.from(value).every((item) => Number.isInteger(item) && item >= 0 && item <= 255);
    }
    const optional = genericType(type, "Optional");
    if (optional?.length === 1) {
      return value === null || validateStateValueForType(value, optional[0], depth + 1);
    }
    const list = genericType(type, "List");
    if (list?.length === 1) {
      return Array.isArray(value)
        && value.every((item) => validateStateValueForType(item, list[0], depth + 1));
    }
    const set = genericType(type, "Set");
    if (set?.length === 1 && Array.isArray(value)) {
      const encoded = value.map((item) => encodeStateValue(item, set[0]));
      return encoded.every(Boolean)
        && encoded.every((item, index) => encoded.findIndex((candidate) => (
          candidate.length === item.length
            && candidate.every((byte, byteIndex) => byte === item[byteIndex])
        )) === index)
        && value.every((item) => validateStateValueForType(item, set[0], depth + 1));
    }
    if (type.endsWith("[]")) {
      return Array.isArray(value)
        && value.every((item) => validateStateValueForType(item, type.slice(0, -2), depth + 1));
    }
    const map = genericType(type, "Map");
    if (map?.length === 2) {
      return !!value
        && typeof value === "object"
        && !Array.isArray(value)
        && Object.entries(value).every(([key, item]) => {
          const keyValid = stringLikeTypes.has(map[0]) && validStringLikeValue(key, map[0])
            || map[0] === "Int" && /^-?\d+$/.test(key)
            || map[0] === "Bool" && /^(true|false)$/.test(key);
          return keyValid && validateStateValueForType(item, map[1], depth + 1);
        });
    }
    const result = genericType(type, "Result");
    if (result?.length === 2 && value && typeof value === "object" && !Array.isArray(value)) {
      const keys = Object.keys(value);
      return keys.length === 1
        && (keys[0] === "Ok"
          ? validateStateValueForType(value.Ok, result[0], depth + 1)
          : keys[0] === "Err" && validateStateValueForType(value.Err, result[1], depth + 1));
    }
    const schema = typeSchemas.get(type);
    if (!schema) return false;
    if (Array.isArray(schema.literals) && schema.literals.length > 0) {
      return typeof value === "string" && schema.literals.includes(value);
    }
    if (!value || typeof value !== "object" || Array.isArray(value)) return false;
    const fields = new Map((schema.fields || []).map((field) => [field.name, field]));
    if (Object.keys(value).some((key) => !fields.has(key))) return false;
    return (schema.fields || []).every((field) => {
      if (!Object.hasOwn(value, field.name)) return !!field.optional;
      const fieldType = field.optional ? `Optional<${field.ty}>` : field.ty;
      return validateStateValueForType(value[field.name], fieldType, depth + 1);
    });
  };

  const loadWasmExecutor = async (url = "/_ax/runtime/axonyx-state-v2.wasm") => {
    if (!window.WebAssembly || !window.fetch) return false;
    try {
      const response = await fetch(url, { cache: "force-cache" });
      if (!response.ok) return false;
      const module = await WebAssembly.instantiate(await response.arrayBuffer(), {});
      const exports = module.instance?.exports;
      if (!exports || exports.ax_state_abi_version?.() !== 3) return false;
      if (typeof exports.ax_state_supports_operation !== "function") return false;
      if (typeof exports.ax_state_apply_number !== "function") return false;
      if (typeof exports.ax_state_apply_bool !== "function") return false;
      if (typeof exports.ax_state_apply_string !== "function") return false;
      if (typeof exports.ax_state_string_buffer_ptr !== "function") return false;
      if (typeof exports.ax_state_string_buffer_capacity !== "function") return false;
      if (typeof exports.ax_state_apply_value !== "function") return false;
      if (typeof exports.ax_state_evaluate_expression !== "function") return false;
      if (typeof exports.ax_state_reconcile_keys !== "function") return false;
      if (typeof exports.ax_state_render_each !== "function") return false;
      if (typeof exports.ax_state_value_buffer_ptr !== "function") return false;
      if (typeof exports.ax_state_value_buffer_capacity !== "function") return false;
      if (!(exports.memory instanceof WebAssembly.Memory)) return false;
      wasmExecutor = exports;
      wasmTextEncoder = new TextEncoder();
      wasmTextDecoder = new TextDecoder("utf-8", { fatal: true });
      executorMode = "wasm";
      window.dispatchEvent(new CustomEvent("axonyx:state-runtime", {
        detail: { protocol: "ax-state/1", executor: executorMode, url },
      }));
      expressionEntries.forEach(updateExpression);
      return true;
    } catch (_) {
      return false;
    }
  };

  const readValue = (node, target) => {
    if (target === "checked") return !!node.checked;
    if (target === "text") return node.textContent || "";
    return node.value ?? node.getAttribute("value") ?? "";
  };

  const castValue = (value, type) => {
    type = unwrapPublicType(type);
    if (type === "Bool") {
      return value === true || value === "true" || value === "on";
    }
    if (numericTypes.has(type)) {
      const next = Number(value);
      if (!Number.isFinite(next)) return value;
      return type === "Int" && !Number.isSafeInteger(next) ? value : next;
    }
    if (stringLikeTypes.has(type)) return value == null ? "" : String(value);
    if (typeof value === "string") {
      try { return JSON.parse(value); } catch (_) { return value; }
    }
    return value;
  };

  const encodeStateValue = (value, type = "Unknown") => {
    if (!wasmTextEncoder) return undefined;
    const seen = new WeakSet();
    const frame = (tag, payload = []) => Uint8Array.from([65, 88, valueFrameVersion, tag, ...payload]);
    const u32 = (value) => {
      const bytes = new Uint8Array(4);
      new DataView(bytes.buffer).setUint32(0, value, true);
      return Array.from(bytes);
    };
    const f64 = (value) => {
      const bytes = new Uint8Array(8);
      new DataView(bytes.buffer).setFloat64(0, value, true);
      return Array.from(bytes);
    };
    const i64 = (value) => {
      const bytes = new Uint8Array(8);
      new DataView(bytes.buffer).setBigInt64(0, BigInt(value), true);
      return Array.from(bytes);
    };
    const visit = (current, depth, typeHint) => {
      if (depth > maxStateValueDepth) throw new Error("state-value-too-deep");
      if (current === null) return frame(0);
      if (current === undefined) throw new Error("undefined-state-value");
      if (typeof current === "string") {
        const bytes = wasmTextEncoder.encode(current);
        return frame(1, [...u32(bytes.length), ...bytes]);
      }
      if (typeof current === "boolean") return frame(2, [current ? 1 : 0]);
      if (typeof current === "number") {
        if (!Number.isFinite(current)) throw new Error("invalid-state-number");
        return Number.isSafeInteger(current)
          ? frame(4, i64(current))
          : frame(3, f64(current));
      }
      if (current instanceof Uint8Array || unwrapPublicType(typeHint) === "Bytes") {
        const bytes = current instanceof Uint8Array ? current : Uint8Array.from(current);
        return frame(5, [...u32(bytes.length), ...bytes]);
      }
      if (current instanceof Set) current = Array.from(current.values());
      if (current instanceof Map) current = Object.fromEntries(current.entries());
      if (Array.isArray(current)) {
        if (seen.has(current)) throw new Error("cyclic-state-value");
        seen.add(current);
        const values = current.map((item) => visit(item, depth + 1, "Unknown"));
        seen.delete(current);
        return frame(6, [...u32(values.length), ...values.flatMap((value) => Array.from(value))]);
      }
      if (typeof current === "object") {
        if (seen.has(current)) throw new Error("cyclic-state-value");
        seen.add(current);
        const entries = Object.keys(current).sort().map((key) => {
          const keyBytes = wasmTextEncoder.encode(key);
          const encoded = visit(current[key], depth + 1, "Unknown");
          return [...u32(keyBytes.length), ...keyBytes, ...encoded];
        });
        seen.delete(current);
        return frame(7, [...u32(entries.length), ...entries.flat()]);
      }
      throw new Error("unsupported-state-value");
    };

    try {
      const bytes = visit(value, 0, type);
      return bytes.length <= maxStateValueBytes ? bytes : undefined;
    } catch (_) {
      return undefined;
    }
  };

  const decodeStateValue = (bytes) => {
    if (!wasmTextDecoder) return undefined;
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    const read = (offset, length) => {
      if (offset < 0 || length < 0 || offset + length > bytes.length) throw new Error("truncated-state-value");
      return bytes.subarray(offset, offset + length);
    };
    const visit = (start, depth) => {
      if (depth > maxStateValueDepth || start + 4 > bytes.length) throw new Error("invalid-state-value");
      if (bytes[start] !== 65 || bytes[start + 1] !== 88 || bytes[start + 2] !== valueFrameVersion) {
        throw new Error("invalid-state-value-frame");
      }
      const tag = bytes[start + 3];
      let cursor = start + 4;
      const readU32 = () => {
        if (cursor + 4 > bytes.length) throw new Error("truncated-state-value");
        const value = view.getUint32(cursor, true);
        cursor += 4;
        return value;
      };
      if (tag === 0) return { value: null, cursor };
      if (tag === 1 || tag === 5) {
        const length = readU32();
        const value = read(cursor, length);
        cursor += length;
        return { value: tag === 1 ? wasmTextDecoder.decode(value) : Array.from(value), cursor };
      }
      if (tag === 2) {
        const value = read(cursor, 1)[0];
        if (value > 1) throw new Error("invalid-state-bool");
        return { value: value === 1, cursor: cursor + 1 };
      }
      if (tag === 3) {
        if (cursor + 8 > bytes.length) throw new Error("truncated-state-value");
        const value = view.getFloat64(cursor, true);
        if (!Number.isFinite(value)) throw new Error("invalid-state-number");
        return { value, cursor: cursor + 8 };
      }
      if (tag === 4) {
        if (cursor + 8 > bytes.length) throw new Error("truncated-state-value");
        const raw = view.getBigInt64(cursor, true);
        const value = Number(raw);
        if (!Number.isSafeInteger(value)) throw new Error("unsafe-state-int");
        return { value, cursor: cursor + 8 };
      }
      if (tag === 6) {
        const count = readU32();
        const value = [];
        for (let index = 0; index < count; index += 1) {
          const nested = visit(cursor, depth + 1);
          value.push(nested.value);
          cursor = nested.cursor;
        }
        return { value, cursor };
      }
      if (tag === 7) {
        const count = readU32();
        const value = {};
        for (let index = 0; index < count; index += 1) {
          const keyLength = readU32();
          const key = wasmTextDecoder.decode(read(cursor, keyLength));
          cursor += keyLength;
          if (["__proto__", "prototype", "constructor"].includes(key) || Object.hasOwn(value, key)) {
            throw new Error("invalid-state-object-key");
          }
          const nested = visit(cursor, depth + 1);
          value[key] = nested.value;
          cursor = nested.cursor;
        }
        return { value, cursor };
      }
      throw new Error("unknown-state-value-tag");
    };

    try {
      const decoded = visit(0, 0);
      return decoded.cursor === bytes.length ? decoded.value : undefined;
    } catch (_) {
      return undefined;
    }
  };

  const stateValuesEqual = (left, right, type) => {
    if (Object.is(left, right)) return true;
    if (valueTypeCode(type) !== 3) return false;
    const leftBytes = encodeStateValue(left, type);
    const rightBytes = encodeStateValue(right, type);
    return !!leftBytes
      && !!rightBytes
      && leftBytes.length === rightBytes.length
      && leftBytes.every((value, index) => value === rightBytes[index]);
  };

  const writeValue = (node, target, value) => {
    if (target.startsWith("boolean:")) {
      const attribute = target.slice("boolean:".length);
      const enabled = value === true;
      node.toggleAttribute(attribute, enabled);
      if (attribute in node) node[attribute] = enabled;
      return;
    }
    const next = value == null ? "" : String(value);
    if (target === "checked") {
      node.checked = value === true || value === "true" || value === "on";
      return;
    }
    if (target === "text") {
      node.textContent = next;
      return;
    }
    if ("value" in node) node.value = next;
    else node.setAttribute("value", next);
  };

  const rejectDomCapability = (node, signal, target, role, reason) => {
    executorStats.rejectedDomCapabilities += 1;
    window.dispatchEvent(new CustomEvent("axonyx:dom-capability-rejected", {
      detail: { protocol: domCapabilityProtocol, signal, target, role, reason },
    }));
    return undefined;
  };

  const registerDomCapability = (node, signal, target, type, role, allowImplicit = false) => {
    let nodeCapabilities = domCapabilities.get(node);
    if (!nodeCapabilities) {
      nodeCapabilities = new Map();
      domCapabilities.set(node, nodeCapabilities);
    }
    const existing = nodeCapabilities.get(target);
    if (existing) {
      if (existing.signal === signal && existing.target === target && existing.role === role) {
        return existing;
      }
      return rejectDomCapability(node, signal, target, role, "capability-conflict");
    }

    const protocol = node.getAttribute("data-ax-dom-protocol");
    const declaredTarget = node.getAttribute("data-ax-dom-write");
    if (!allowImplicit && protocol !== domCapabilityProtocol) {
      return rejectDomCapability(node, signal, target, role, "invalid-protocol");
    }
    if (!allowImplicit && declaredTarget !== target) {
      return rejectDomCapability(node, signal, target, role, "target-mismatch");
    }
    const booleanTarget = target.startsWith("boolean:")
      ? target.slice("boolean:".length)
      : undefined;
    if (!domWriteTargets.has(target) && !expressionBooleanTargets.has(booleanTarget)) {
      return rejectDomCapability(node, signal, target, role, "unsupported-target");
    }
    if (target === "checked" && !("checked" in node)) {
      return rejectDomCapability(node, signal, target, role, "unsupported-node-target");
    }

    const capability = Object.freeze({ node, signal, target, type, role });
    nodeCapabilities.set(target, capability);
    validDomCapabilities.add(capability);
    domCapabilityList.push(capability);
    executorStats.registeredDomCapabilities += 1;
    return capability;
  };

  const writeDomCapability = (capability, value) => {
    if (!capability || !validDomCapabilities.has(capability)) {
      executorStats.rejectedDomWrites += 1;
      return false;
    }
    writeValue(capability.node, capability.target, value);
    executorStats.appliedDomWrites += 1;
    return true;
  };

  const utf8ByteLength = (value) => {
    if (typeof TextEncoder !== "function") return undefined;
    return new TextEncoder().encode(String(value)).length;
  };

  const rejectStorageCapability = (signal, scope, reason) => {
    executorStats.rejectedStorageCapabilities += 1;
    window.dispatchEvent(new CustomEvent("axonyx:storage-capability-rejected", {
      detail: { protocol: storageCapabilityProtocol, signal, scope, reason },
    }));
    return undefined;
  };

  const storageArea = (scope) => {
    try {
      return scope === "local" ? window.localStorage : window.sessionStorage;
    } catch (_) {
      return undefined;
    }
  };

  const registerStorageCapability = (signal, type, persistence) => {
    if (!persistence || typeof persistence !== "object") return undefined;
    const scope = persistence.scope;
    const key = persistence.key;
    if (persistence.protocol !== storageCapabilityProtocol) {
      return rejectStorageCapability(signal, scope, "invalid-protocol");
    }
    if (!storageScopes.has(scope)) {
      return rejectStorageCapability(signal, scope, "unsupported-scope");
    }
    const keyBytes = typeof key === "string" ? utf8ByteLength(key) : undefined;
    if (!key || keyBytes === undefined || keyBytes > maxStorageKeyBytes || /[\u0000-\u001f\u007f]/.test(key)) {
      return rejectStorageCapability(signal, scope, "invalid-key");
    }
    if (!operationsForType(type)) {
      return rejectStorageCapability(signal, scope, "unsupported-type");
    }

    const existing = storageCapabilities.get(signal);
    if (existing) {
      if (existing.scope === scope && existing.key === key && existing.type === type) return existing;
      return rejectStorageCapability(signal, scope, "signal-capability-conflict");
    }
    const storageKey = `${scope}\u0000${key}`;
    if (storageCapabilityKeys.has(storageKey)) {
      return rejectStorageCapability(signal, scope, "storage-key-conflict");
    }

    const capability = Object.freeze({ signal, type, scope, key });
    storageCapabilities.set(signal, capability);
    storageCapabilityKeys.set(storageKey, capability);
    validStorageCapabilities.add(capability);
    storageCapabilityList.push(capability);
    executorStats.registeredStorageCapabilities += 1;
    return capability;
  };

  const validateStoredValue = (capability, envelope) => {
    if (!envelope || typeof envelope !== "object") return { ok: false, reason: "invalid-envelope" };
    if (envelope.protocol !== storageValueProtocol) return { ok: false, reason: "invalid-value-protocol" };
    if (envelope.type !== capability.type) return { ok: false, reason: "stored-type-mismatch" };
    const normalizedType = unwrapPublicType(capability.type);
    if (stringLikeTypes.has(normalizedType)) {
      const bytes = typeof envelope.value === "string" ? utf8ByteLength(envelope.value) : undefined;
      if (bytes === undefined || bytes > maxStateEventStringBytes) {
        return { ok: false, reason: "invalid-string-value" };
      }
    } else if (numericTypes.has(normalizedType)) {
      if (typeof envelope.value !== "number" || !Number.isFinite(envelope.value)) {
        return { ok: false, reason: "invalid-number-value" };
      }
      if (normalizedType === "Int" && !Number.isSafeInteger(envelope.value)) {
        return { ok: false, reason: "invalid-int-value" };
      }
    } else if (normalizedType === "Bool" && typeof envelope.value !== "boolean") {
      return { ok: false, reason: "invalid-bool-value" };
    } else if (!validateStateValueForType(envelope.value, normalizedType)
      || !encodeStateValue(envelope.value, normalizedType)) {
      return { ok: false, reason: "invalid-structured-value" };
    }
    return { ok: true, value: envelope.value };
  };

  const restoreStorageCapability = (capability) => {
    if (!capability || !validStorageCapabilities.has(capability)) {
      executorStats.rejectedStorageReads += 1;
      return false;
    }
    const area = storageArea(capability.scope);
    if (!area) return false;
    try {
      const raw = area.getItem(capability.key);
      if (raw === null) return false;
      const validation = validateStoredValue(capability, JSON.parse(raw));
      if (!validation.ok) {
        executorStats.rejectedStorageReads += 1;
        window.dispatchEvent(new CustomEvent("axonyx:storage-value-rejected", {
          detail: {
            protocol: storageCapabilityProtocol,
            signal: capability.signal,
            scope: capability.scope,
            reason: validation.reason,
          },
        }));
        return false;
      }
      hydratedStorageSignals.add(capability.signal);
      writeSignal(capability.signal, validation.value, `storage:${capability.scope}`, false);
      executorStats.restoredStorageValues += 1;
      return true;
    } catch (_) {
      executorStats.rejectedStorageReads += 1;
      return false;
    }
  };

  const persistStorageCapability = (signal, value, source) => {
    const sourceName = String(source);
    if (sourceName.startsWith("snapshot") || sourceName.startsWith("storage:")) return false;
    const capability = storageCapabilities.get(signal);
    if (!capability) {
      if (!storageManifestReady) {
        pendingStorageWrites.set(signal, { value, source: sourceName });
        executorStats.queuedStorageWrites += 1;
      }
      return false;
    }
    if (!validStorageCapabilities.has(capability)) {
      executorStats.rejectedStorageWrites += 1;
      return false;
    }
    const validation = validateStoredValue(capability, {
      protocol: storageValueProtocol,
      type: capability.type,
      value,
    });
    if (!validation.ok) {
      executorStats.rejectedStorageWrites += 1;
      return false;
    }
    const area = storageArea(capability.scope);
    if (!area) return false;
    try {
      area.setItem(capability.key, JSON.stringify({
        protocol: storageValueProtocol,
        type: capability.type,
        value: validation.value,
      }));
      executorStats.persistedStorageValues += 1;
      return true;
    } catch (_) {
      executorStats.rejectedStorageWrites += 1;
      return false;
    }
  };

  const valueFromSnapshot = (entry) => {
    if (!entry || typeof entry !== "object") return entry;
    const value = entry.value;
    if (value && typeof value === "object" && "kind" in value) {
      if (value.kind === "null") return null;
      if (value.kind === "list" && Array.isArray(value.value)) {
        return value.value.map((item) => valueFromSnapshot({ value: item }));
      }
      if (value.kind === "object" && value.value && typeof value.value === "object") {
        return Object.fromEntries(
          Object.entries(value.value).map(([key, item]) => [key, valueFromSnapshot({ value: item })]),
        );
      }
      if (value.kind === "bytes" && Array.isArray(value.value)) return value.value.slice();
      return value.value;
    }
    return value;
  };

  const getTabId = () => {
    try {
      const key = "axonyx:tab-id";
      let value = window.sessionStorage && window.sessionStorage.getItem(key);
      if (!value) {
        value = "tab-" + Math.random().toString(36).slice(2) + Date.now().toString(36);
        if (window.sessionStorage) window.sessionStorage.setItem(key, value);
      }
      return value;
    } catch (_) {
      return "tab-" + Math.random().toString(36).slice(2);
    }
  };

  const tabId = getTabId();

  const stateRequestHeaders = () => ({
    "X-Axonyx-State-Protocol": "ax-state/1",
    "X-Axonyx-Tab": tabId,
  });

  const emitPatch = (signal, value, source) => {
    const detail = { op: "set", signal, value, source };
    window.dispatchEvent(new CustomEvent("axonyx:state-patch", { detail }));
  };

  const componentSignalAlias = (signal) => {
    if (!signal || !signal.startsWith("component:")) return undefined;
    const parts = signal.split(":");
    if (parts.length < 5) return undefined;
    const component = parts[1];
    const name = parts[parts.length - 2];
    const index = parts[parts.length - 1] || "1";
    return aliases.get(`${component}.${name}`) || aliases.get(`__ax_component_state__:${component}:${name}:${index}`);
  };

  const canonicalSignal = (signal) => aliases.get(signal) || componentSignalAlias(signal) || signal;

  const bindAlias = (alias, signal) => {
    if (!alias || !signal) return;
    aliases.set(alias, signal);
  };

  const moveSignalBucket = (bucket, from, to) => {
    if (!from || !to || from === to || !bucket.has(from)) return;
    const current = bucket.get(from) || [];
    if (!bucket.has(to)) bucket.set(to, []);
    bucket.get(to).push(...current);
    bucket.delete(from);
  };

  const indexExpressionEntry = (entry) => {
    entry.signals.forEach((signal) => {
      if (!expressions.has(signal)) expressions.set(signal, []);
      if (!expressions.get(signal).includes(entry)) expressions.get(signal).push(entry);
    });
  };

  const rebindExpressions = () => {
    expressions.clear();
    expressionEntries.forEach((entry) => {
      entry.signals = entry.signals.map(canonicalSignal);
      indexExpressionEntry(entry);
    });
  };

  const rebindAliasedSignals = () => {
    aliases.forEach((signal, alias) => {
      if (alias === signal) return;
      moveSignalBucket(bindings, alias, signal);
      moveSignalBucket(readBindings, alias, signal);
      moveSignalBucket(subscribers, alias, signal);
      moveSignalBucket(conditions, alias, signal);
      moveSignalBucket(matches, alias, signal);
      moveSignalBucket(eachBindings, alias, signal);
      (eachBindings.get(signal) || []).forEach((entry) => { entry.signal = signal; });
      if (state.has(alias) && !state.has(signal)) state.set(signal, state.get(alias));
      if (types.has(alias) && !types.has(signal)) types.set(signal, types.get(alias));
      document.querySelectorAll(`[data-ax-signal="${alias}"]`).forEach((node) => {
        node.setAttribute("data-ax-signal", signal);
      });
      document.querySelectorAll(`[data-ax-state-key="${alias}"]`).forEach((node) => {
        node.setAttribute("data-ax-state-key", signal);
      });
      document.querySelectorAll(`[data-ax-state-if-signal="${alias}"]`).forEach((node) => {
        node.setAttribute("data-ax-state-if-signal", signal);
      });
      document.querySelectorAll(`[data-ax-state-match-signal="${alias}"]`).forEach((node) => {
        node.setAttribute("data-ax-state-match-signal", signal);
      });
    });
    rebindExpressions();
  };

  const rebindPendingStorageWrites = () => {
    Array.from(pendingStorageWrites.entries()).forEach(([signal, pending]) => {
      const canonical = canonicalSignal(signal);
      if (canonical === signal) return;
      pendingStorageWrites.delete(signal);
      pendingStorageWrites.set(canonical, pending);
    });
  };

  const hydrateStorageCapability = (capability) => {
    const pending = pendingStorageWrites.get(capability.signal);
    if (!pending) return restoreStorageCapability(capability);
    pendingStorageWrites.delete(capability.signal);
    if (!persistStorageCapability(capability.signal, pending.value, pending.source)) return false;
    hydratedStorageSignals.add(capability.signal);
    executorStats.flushedStorageWrites += 1;
    return true;
  };

  const settleStorageManifest = () => {
    storageManifestReady = true;
    pendingStorageWrites.clear();
  };

  const notifySubscribers = (signal, value, source) => {
    const detail = { signal, value, source };
    window.dispatchEvent(new CustomEvent("axonyx:state-change", { detail }));
    (subscribers.get(signal) || []).forEach((listener) => listener(value, detail));
  };

  const register = (node) => {
    const rawSignal = node.getAttribute("data-ax-signal");
    const signal = canonicalSignal(rawSignal);
    if (!signal) return;
    if (rawSignal !== signal) node.setAttribute("data-ax-signal", signal);
    const target = node.getAttribute("data-ax-bind") || "value";
    const type = node.getAttribute("data-ax-state-type") || "String";
    const capability = registerDomCapability(node, signal, target, type, "binding");
    if (!capability) return;
    const initial = castValue(readValue(node, target), type);
    if (!types.has(signal)) types.set(signal, type);
    if (!state.has(signal)) state.set(signal, initial);
    writeDomCapability(capability, state.get(signal));
    if (!bindings.has(signal)) bindings.set(signal, []);
    bindings.get(signal).push(capability);
  };

  const registerRead = (node) => {
    const name = node.getAttribute("data-ax-state-name");
    if (!name) return;
    const target = node.getAttribute("data-ax-state-target") || "text";
    const signal = canonicalSignal(metadataByName.get(name) || node.getAttribute("data-ax-state-key"));
    if (!signal) return;
    const type = types.get(signal) || "String";
    const capability = registerDomCapability(node, signal, target, type, "named-read", true);
    if (!capability) return;
    node.setAttribute("data-ax-state-key", signal);
    if (!readBindings.has(signal)) readBindings.set(signal, []);
    if (!readBindings.get(signal).includes(capability)) readBindings.get(signal).push(capability);
    if (state.has(signal)) {
      writeDomCapability(capability, state.get(signal));
      node.setAttribute("data-ax-state-source", "state");
    }
  };

  const registerReads = () => {
    document.querySelectorAll("[data-ax-state-name]").forEach(registerRead);
  };

  const evaluateCondition = (entry, current) => {
    const expected = castValue(entry.node.getAttribute("data-ax-state-if-value"), entry.type);
    if (entry.op === "truthy") return !!current;
    if (entry.op === "falsy") return !current;
    if (entry.op === "eq") return current === expected;
    if (entry.op === "ne") return current !== expected;
    if (entry.op === "gt") return current > expected;
    if (entry.op === "ge") return current >= expected;
    if (entry.op === "lt") return current < expected;
    if (entry.op === "le") return current <= expected;
    return false;
  };

  const updateCondition = (entry, current) => {
    const active = evaluateCondition(entry, current);
    entry.node.querySelectorAll(":scope > [data-ax-state-if-branch]").forEach((branch) => {
      const show = branch.getAttribute("data-ax-state-if-branch") === (active ? "then" : "else");
      branch.hidden = !show;
      branch.style.display = show ? "contents" : "none";
    });
  };

  const registerCondition = (node) => {
    const rawSignal = node.getAttribute("data-ax-state-if-signal");
    const signal = canonicalSignal(rawSignal);
    if (!signal) return;
    if (rawSignal !== signal) node.setAttribute("data-ax-state-if-signal", signal);
    const type = node.getAttribute("data-ax-state-if-type") || "String";
    const initial = castValue(node.getAttribute("data-ax-state-if-initial"), type);
    const entry = {
      node,
      type,
      op: node.getAttribute("data-ax-state-if-op") || "truthy",
    };
    if (!types.has(signal)) types.set(signal, type);
    if (!state.has(signal)) state.set(signal, initial);
    if (!conditions.has(signal)) conditions.set(signal, []);
    conditions.get(signal).push(entry);
    updateCondition(entry, state.get(signal));
  };

  const updateMatch = (entry, current) => {
    const value = current == null ? "" : String(current);
    let matched = false;
    const branches = Array.from(
      entry.node.querySelectorAll(":scope > [data-ax-state-match-branch]"),
    );
    branches.forEach((branch) => {
      if (branch.getAttribute("data-ax-state-match-branch") !== "case") return;
      const show = !matched && branch.getAttribute("data-ax-state-match-value") === value;
      if (show) matched = true;
      branch.hidden = !show;
      branch.style.display = show ? "contents" : "none";
    });
    branches.forEach((branch) => {
      if (branch.getAttribute("data-ax-state-match-branch") !== "default") return;
      branch.hidden = matched;
      branch.style.display = matched ? "none" : "contents";
    });
  };

  const registerMatch = (node) => {
    const rawSignal = node.getAttribute("data-ax-state-match-signal");
    const signal = canonicalSignal(rawSignal);
    if (!signal) return;
    if (rawSignal !== signal) node.setAttribute("data-ax-state-match-signal", signal);
    const type = node.getAttribute("data-ax-state-match-type") || "String";
    const literalSource = node.getAttribute("data-ax-state-match-literals");
    if (literalSource && !typeSchemas.has(type)) {
      try {
        const literals = JSON.parse(literalSource);
        if (Array.isArray(literals)
          && literals.length > 0
          && literals.every((literal) => typeof literal === "string")
          && new Set(literals).size === literals.length) {
          typeSchemas.set(type, { name: type, literals });
        }
      } catch (_) {}
    }
    const initial = castValue(node.getAttribute("data-ax-state-match-initial"), type);
    const entry = { node, type };
    if (!types.has(signal)) types.set(signal, type);
    if (!state.has(signal)) state.set(signal, initial);
    if (!matches.has(signal)) matches.set(signal, []);
    matches.get(signal).push(entry);
    updateMatch(entry, state.get(signal));
  };

  const rejectExpression = (node, index, reason) => {
    executorStats.rejectedExpressions += 1;
    window.dispatchEvent(new CustomEvent("axonyx:expression-rejected", {
      detail: { protocol: "ax-expression/1", index, reason },
    }));
    return undefined;
  };

  const decodeHex = (source) => {
    if (typeof source !== "string" || source.length === 0 || source.length % 2 !== 0) {
      return undefined;
    }
    const bytes = new Uint8Array(source.length / 2);
    for (let index = 0; index < bytes.length; index += 1) {
      const value = Number.parseInt(source.slice(index * 2, index * 2 + 2), 16);
      if (!Number.isInteger(value)) return undefined;
      bytes[index] = value;
    }
    return bytes;
  };

  const expressionRequest = (entry) => {
    const values = entry.signals.map((signal, index) => {
      if (!state.has(signal)) return undefined;
      return encodeStateValue(state.get(signal), entry.types[index]);
    });
    if (values.some((value) => !value)) return undefined;
    const length = 4 + entry.program.length + 4
      + values.reduce((total, value) => total + value.length, 0);
    if (length > maxStateValueBytes) return undefined;
    const request = new Uint8Array(length);
    const view = new DataView(request.buffer);
    let cursor = 0;
    view.setUint32(cursor, entry.program.length, true);
    cursor += 4;
    request.set(entry.program, cursor);
    cursor += entry.program.length;
    view.setUint32(cursor, values.length, true);
    cursor += 4;
    values.forEach((value) => {
      request.set(value, cursor);
      cursor += value.length;
    });
    return request;
  };

  const evaluateWasmExpression = (entry) => {
    if (!wasmExecutor || typeof wasmExecutor.ax_state_evaluate_expression !== "function") {
      return undefined;
    }
    const request = expressionRequest(entry);
    if (!request) return undefined;
    const capacity = wasmExecutor.ax_state_value_buffer_capacity();
    const pointer = wasmExecutor.ax_state_value_buffer_ptr();
    if (request.length > capacity
      || pointer + request.length > wasmExecutor.memory.buffer.byteLength) return undefined;
    new Uint8Array(wasmExecutor.memory.buffer, pointer, request.length).set(request);
    const resultLength = wasmExecutor.ax_state_evaluate_expression(request.length) >>> 0;
    if (resultLength === 0xffffffff || resultLength > capacity
      || pointer + resultLength > wasmExecutor.memory.buffer.byteLength) return undefined;
    return decodeStateValue(
      new Uint8Array(wasmExecutor.memory.buffer, pointer, resultLength),
    );
  };

  const updateExpression = (entry) => {
    const value = evaluateWasmExpression(entry);
    if (value === undefined) return false;
    if (entry.each) {
      if (!Array.isArray(value)) {
        rejectExpression(entry.node, entry.index, "each-target-type-mismatch");
        return false;
      }
      if (!stateValuesEqual(entry.each.items, value, "Unknown")
        && !reconcileEach(entry.each, value)) return false;
      executorStats.expressionEvaluations += 1;
      return true;
    }
    if (entry.target.startsWith("boolean:") && typeof value !== "boolean") {
      rejectExpression(entry.node, entry.index, "boolean-target-type-mismatch");
      return false;
    }
    if (!writeDomCapability(entry.capability, value)) return false;
    executorStats.expressionEvaluations += 1;
    return true;
  };

  const eachRootSelector = 'ax-state-each[data-ax-each-protocol="ax-each/1"], tbody[data-ax-each-protocol="ax-each/1"][data-ax-each-row-mode="tr"]';

  const registerExpressions = (node) => {
    if (node.getAttribute("data-ax-expression-protocol") !== "ax-expression/1") {
      rejectExpression(node, -1, "invalid-protocol");
      return;
    }
    const count = Number(node.getAttribute("data-ax-expression-count"));
    if (!Number.isInteger(count) || count < 1 || count > 16) {
      rejectExpression(node, -1, "invalid-count");
      return;
    }
    for (let index = 0; index < count; index += 1) {
      const prefix = `data-ax-expression-${index}`;
      const program = decodeHex(node.getAttribute(`${prefix}-program`));
      let signals;
      let dependencyTypes;
      let initials;
      try {
        signals = JSON.parse(node.getAttribute(`${prefix}-signals`) || "null");
        dependencyTypes = JSON.parse(node.getAttribute(`${prefix}-types`) || "null");
        initials = JSON.parse(node.getAttribute(`${prefix}-initials`) || "null");
      } catch (_) {
        rejectExpression(node, index, "invalid-metadata");
        continue;
      }
      const target = node.getAttribute(`${prefix}-target`);
      if (!program || program.length < 4 || program[0] !== 65 || program[1] !== 88
        || program[2] !== 69 || program[3] !== 1) {
        rejectExpression(node, index, "invalid-program");
        continue;
      }
      if (!Array.isArray(signals) || !Array.isArray(dependencyTypes) || !Array.isArray(initials)
        || signals.length === 0 || signals.length !== dependencyTypes.length
        || signals.length !== initials.length
        || signals.some((signal) => typeof signal !== "string" || !signal)
        || dependencyTypes.some((type) => typeof type !== "string" || !type)
        || initials.some((initial) => typeof initial !== "string")) {
        rejectExpression(node, index, "invalid-dependencies");
        continue;
      }
      const eachTarget = target === "each" && count === 1 && node.matches(eachRootSelector)
        && !node.hasAttribute("data-ax-each-signal");
      const validTarget = eachTarget || target === "text"
        || target?.startsWith("boolean:")
          && expressionBooleanTargets.has(target.slice("boolean:".length));
      if (!validTarget) {
        rejectExpression(node, index, "unsupported-target");
        continue;
      }
      signals = signals.map(canonicalSignal);
      signals.forEach((signal, dependencyIndex) => {
        const type = dependencyTypes[dependencyIndex];
        if (!types.has(signal)) types.set(signal, type);
        if (!state.has(signal)) state.set(signal, castValue(initials[dependencyIndex], type));
      });
      const expressionId = `expression:${index}:${signals.join("|")}`;
      const each = eachTarget ? prepareEach(node, expressionId, "Unknown") : undefined;
      if (eachTarget && !each) continue;
      const capability = eachTarget ? undefined : registerDomCapability(
        node,
        expressionId,
        target,
        target === "text" ? "String" : "Bool",
        "expression",
        true,
      );
      if (!each && !capability) {
        rejectExpression(node, index, "capability-rejected");
        continue;
      }
      const entry = {
        node,
        index,
        program,
        signals,
        types: dependencyTypes,
        target,
        capability,
        each,
      };
      expressionEntries.push(entry);
      indexExpressionEntry(entry);
      updateExpression(entry);
    }
  };

  const eachKeyIdentity = (value, expectedKind = "") => {
    if (typeof value === "string" && (!expectedKind || expectedKind === "string")) {
      return `string:${value}`;
    }
    if (typeof value === "boolean" && (!expectedKind || expectedKind === "bool")) {
      return `bool:${value}`;
    }
    if (typeof value === "number" && Number.isFinite(value)) {
      const kind = expectedKind || (Number.isSafeInteger(value) ? "number" : "float");
      if (kind === "number" && Number.isSafeInteger(value) || kind === "float") {
        return `${kind}:${value}`;
      }
    }
    return undefined;
  };

  const eachItemKey = (item, path, keyKind) => {
    if (!path) return eachKeyIdentity(item, keyKind);
    let value = item;
    for (const part of path.split(".")) {
      if (!value || typeof value !== "object" || !Object.hasOwn(value, part)) return undefined;
      value = value[part];
    }
    return eachKeyIdentity(value, keyKind);
  };

  const eachKeys = (items, path, keyKind) => {
    if (!Array.isArray(items)) return undefined;
    const keys = items.map((item) => eachItemKey(item, path, keyKind));
    if (keys.some((key) => !key) || new Set(keys).size !== keys.length) return undefined;
    return keys;
  };

  const fallbackEachPlan = (oldKeys, nextKeys) => {
    const oldSet = new Set(oldKeys);
    const nextSet = new Set(nextKeys);
    return {
      removed: oldKeys.filter((key) => !nextSet.has(key)),
      inserted: nextKeys.filter((key) => !oldSet.has(key)),
      order: nextKeys.filter((key) => oldSet.has(key)),
    };
  };

  const planEachReconciliation = (oldKeys, nextKeys) => {
    if (!wasmExecutor || typeof wasmExecutor.ax_state_reconcile_keys !== "function") {
      return fallbackEachPlan(oldKeys, nextKeys);
    }
    const bytes = encodeStateValue({ old: oldKeys, next: nextKeys }, "Unknown");
    const capacity = wasmExecutor.ax_state_value_buffer_capacity();
    const pointer = wasmExecutor.ax_state_value_buffer_ptr();
    if (!bytes || bytes.length > capacity
      || pointer + bytes.length > wasmExecutor.memory.buffer.byteLength) {
      return fallbackEachPlan(oldKeys, nextKeys);
    }
    new Uint8Array(wasmExecutor.memory.buffer, pointer, bytes.length).set(bytes);
    const resultLength = wasmExecutor.ax_state_reconcile_keys(bytes.length) >>> 0;
    if (resultLength === 0xffffffff || resultLength > capacity) {
      return fallbackEachPlan(oldKeys, nextKeys);
    }
    const plan = decodeStateValue(
      new Uint8Array(wasmExecutor.memory.buffer, pointer, resultLength),
    );
    return plan && Array.isArray(plan.removed) && Array.isArray(plan.inserted)
      && Array.isArray(plan.order)
      ? plan
      : fallbackEachPlan(oldKeys, nextKeys);
  };

  const rejectEach = (entry, reason, nextValue) => {
    executorStats.rejectedEachLists += 1;
    entry.node.setAttribute("data-ax-each-status", "rejected");
    window.dispatchEvent(new CustomEvent("axonyx:each-rejected", {
      detail: { protocol: "ax-each/1", signal: entry.signal, reason, value: nextValue },
    }));
    return false;
  };

  const requireEachRefresh = (entry, reason, nextValue, plan) => {
    executorStats.eachRefreshesRequired += 1;
    entry.node.setAttribute("data-ax-each-status", "refresh-required");
    window.dispatchEvent(new CustomEvent("axonyx:each-refresh-required", {
      detail: { protocol: "ax-each/1", signal: entry.signal, reason, value: nextValue, plan },
    }));
    return false;
  };

  const eachRenderValue = (item, path) => {
    let value = item;
    if (!path) return { ok: true, value };
    for (const part of path.split(".")) {
      if (!value || typeof value !== "object" || !Object.hasOwn(value, part)) {
        return { ok: false };
      }
      value = value[part];
    }
    return { ok: true, value };
  };

  const eachRenderScalar = (value) => {
    if (value === null || value === undefined) return { ok: true, value: "" };
    if (["string", "number", "boolean"].includes(typeof value)) {
      return { ok: true, value: String(value) };
    }
    return { ok: false };
  };

  const safeEachUrl = (target, value) => {
    if (!["href", "src", "action", "formaction"].includes(target)) return true;
    const normalized = value.trim().toLowerCase();
    return normalized.startsWith("/") || normalized.startsWith("./")
      || normalized.startsWith("../") || normalized.startsWith("#")
      || normalized.startsWith("https://") || normalized.startsWith("http://")
      || normalized.startsWith("mailto:") || normalized.startsWith("tel:");
  };

  const eachRenderNodes = (root) => {
    const nodes = [];
    if (root?.matches?.("[data-ax-each-render-target], [data-ax-each-render-attrs]")) {
      nodes.push(root);
    }
    if (typeof root?.querySelectorAll === "function") {
      nodes.push(...root.querySelectorAll(
        "[data-ax-each-render-target], [data-ax-each-render-attrs]",
      ));
    }
    return nodes;
  };

  const resolveEachRenderValues = (item, paths) => {
    if (!wasmExecutor || typeof wasmExecutor.ax_state_render_each !== "function") {
      const resolved = paths.map((path) => eachRenderValue(item, path));
      return resolved.every((entry) => entry.ok)
        ? resolved.map((entry) => entry.value)
        : undefined;
    }
    const bytes = encodeStateValue({ item, paths }, "Unknown");
    const capacity = wasmExecutor.ax_state_value_buffer_capacity();
    const pointer = wasmExecutor.ax_state_value_buffer_ptr();
    if (!bytes || bytes.length > capacity
      || pointer + bytes.length > wasmExecutor.memory.buffer.byteLength) {
      return undefined;
    }
    new Uint8Array(wasmExecutor.memory.buffer, pointer, bytes.length).set(bytes);
    const resultLength = wasmExecutor.ax_state_render_each(bytes.length) >>> 0;
    if (resultLength === 0xffffffff || resultLength > capacity) return undefined;
    const values = decodeStateValue(
      new Uint8Array(wasmExecutor.memory.buffer, pointer, resultLength),
    );
    return Array.isArray(values) && values.length === paths.length ? values : undefined;
  };

  const planEachRenderWrites = (root, item) => {
    const capabilities = [];
    for (const node of eachRenderNodes(root)) {
      if (node.getAttribute("data-ax-each-render-target") === "text") {
        capabilities.push({
          node,
          mode: "text",
          path: node.getAttribute("data-ax-each-render-path") || "",
        });
      }

      const rawAttrs = node.getAttribute("data-ax-each-render-attrs");
      if (!rawAttrs) continue;
      let bindings;
      try {
        bindings = JSON.parse(rawAttrs);
      } catch {
        return undefined;
      }
      if (!Array.isArray(bindings)) return undefined;
      for (const binding of bindings) {
        if (!binding || typeof binding.target !== "string"
          || typeof binding.path !== "string"
          || !["attribute", "boolean"].includes(binding.mode)
          || binding.target.toLowerCase().startsWith("on")) {
          return undefined;
        }
        capabilities.push({
          node,
          mode: binding.mode,
          target: binding.target,
          path: binding.path,
        });
      }
    }
    const values = resolveEachRenderValues(item, capabilities.map((entry) => entry.path));
    if (!values) return undefined;

    const writes = [];
    for (let index = 0; index < capabilities.length; index += 1) {
      const capability = capabilities[index];
      const value = values[index];
      if (capability.mode === "boolean") {
        if (typeof value !== "boolean") return undefined;
        writes.push({ ...capability, value });
        continue;
      }
      const scalar = eachRenderScalar(value);
      if (!scalar.ok
        || capability.mode === "attribute"
          && !safeEachUrl(capability.target, scalar.value)) {
        return undefined;
      }
      writes.push({ ...capability, value: scalar.value });
    }
    return writes;
  };

  const commitEachRenderWrites = (writes) => {
    writes.forEach((write) => {
      if (write.mode === "text") {
        write.node.textContent = write.value;
      } else if (write.mode === "boolean") {
        if (write.value) write.node.setAttribute(write.target, "");
        else write.node.removeAttribute(write.target);
      } else {
        write.node.setAttribute(write.target, write.value);
        if (write.target === "value" && "value" in write.node) write.node.value = write.value;
      }
    });
  };

  const createEachItem = (entry, key, item) => {
    if (!entry.template?.content || typeof document.createElement !== "function") return undefined;
    const fragment = entry.template.content.cloneNode(true);
    const writes = planEachRenderWrites(fragment, item);
    if (!writes) return undefined;
    const node = entry.nativeRows ? fragment.firstElementChild : document.createElement("ax-each-item");
    if (entry.nativeRows) {
      if (fragment.childElementCount !== 1 || !node?.matches("tr")) return undefined;
    } else {
      node.setAttribute("style", "display: contents");
      node.append(fragment);
    }
    node.setAttribute("data-ax-each-key-id", key);
    node.setAttribute("data-ax-each-key", key.slice(key.indexOf(":") + 1));
    commitEachRenderWrites(writes);
    return node;
  };

  const reconcileEach = (entry, nextValue) => {
    const oldKeys = eachKeys(entry.items, entry.keyPath, entry.keyKind);
    const nextKeys = eachKeys(nextValue, entry.keyPath, entry.keyKind);
    if (!oldKeys || !nextKeys) return rejectEach(entry, "invalid-or-duplicate-key", nextValue);
    const plan = planEachReconciliation(oldKeys, nextKeys);
    if (nextKeys.length === 0 && !entry.emptyNode && !entry.nativeRows) {
      return requireEachRefresh(entry, "empty-render-program-required", nextValue, plan);
    }

    const oldItems = new Map(oldKeys.map((key, index) => [key, entry.items[index]]));
    const nextItems = new Map(nextKeys.map((key, index) => [key, nextValue[index]]));
    const changed = plan.order.some((key) => (
      !stateValuesEqual(oldItems.get(key), nextItems.get(key), "Unknown")
    ));
    if (!entry.renderReady && (changed || plan.inserted.length > 0)) {
      return requireEachRefresh(
        entry,
        plan.inserted.length > 0
          ? "item-render-program-required"
          : "item-update-program-required",
        nextValue,
        plan,
      );
    }
    const nodes = new Map(entry.itemsNodes.map((node) => [node.getAttribute("data-ax-each-key-id"), node]));
    const pendingWrites = [];
    for (const key of plan.order) {
      if (stateValuesEqual(oldItems.get(key), nextItems.get(key), "Unknown")) continue;
      const writes = planEachRenderWrites(nodes.get(key), nextItems.get(key));
      if (!writes) return requireEachRefresh(entry, "item-update-program-required", nextValue, plan);
      pendingWrites.push(writes);
    }
    for (const key of plan.inserted) {
      const node = createEachItem(entry, key, nextItems.get(key));
      if (!node) return requireEachRefresh(entry, "item-render-program-required", nextValue, plan);
      nodes.set(key, node);
    }

    plan.removed.forEach((key) => nodes.get(key)?.remove());
    pendingWrites.forEach(commitEachRenderWrites);
    let anchor = entry.emptyNode || entry.template || null;
    [...nextKeys].reverse().forEach((key) => {
      const node = nodes.get(key);
      if (node) {
        if (node.nextSibling !== anchor) entry.node.insertBefore(node, anchor);
        anchor = node;
      }
    });
    if (entry.emptyNode) {
      entry.emptyNode.hidden = nextKeys.length !== 0;
      if (!entry.nativeRows) {
        entry.emptyNode.style.display = nextKeys.length === 0 ? "contents" : "none";
      }
    }
    entry.items = nextValue;
    entry.itemsNodes = Array.from(entry.node.children)
      .filter((node) => node.matches(entry.rowSelector));
    entry.node.setAttribute("data-ax-each-status", "reconciled");
    executorStats.reconciledEachLists += 1;
    window.dispatchEvent(new CustomEvent("axonyx:each-reconciled", {
      detail: { protocol: "ax-each/1", signal: entry.signal, plan },
    }));
    return true;
  };

  const prepareEach = (node, signal, type) => {
    const items = castValue(node.getAttribute("data-ax-each-initial") || "[]", type);
    const nativeRows = node.matches('tbody[data-ax-each-row-mode="tr"]');
    const rowSelector = nativeRows ? "tr[data-ax-each-key-id]" : "ax-each-item[data-ax-each-key-id]";
    const emptySelector = nativeRows ? "tr[data-ax-each-empty]" : "ax-each-empty";
    const itemsNodes = Array.from(node.children)
      .filter((child) => child.matches(rowSelector));
    const entry = {
      node,
      signal,
      type,
      nativeRows,
      rowSelector,
      keyPath: node.getAttribute("data-ax-each-key-path") || "",
      keyKind: node.getAttribute("data-ax-each-key-kind") || "",
      renderReady: node.getAttribute("data-ax-each-render-status") === "ready",
      items: Array.isArray(items) ? items : [],
      itemsNodes,
      emptyNode: Array.from(node.children).find((child) => child.matches(emptySelector)),
      template: Array.from(node.children).find((child) => (
        child.matches("template[data-ax-each-render-protocol='ax-each-render/1']")
      )),
    };
    const domKeys = itemsNodes.map((child) => child.getAttribute("data-ax-each-key-id"));
    const initialKeys = eachKeys(entry.items, entry.keyPath, entry.keyKind);
    if (!Array.isArray(items) || !initialKeys || domKeys.length !== initialKeys.length
      || domKeys.some((key, index) => key !== initialKeys[index])) {
      rejectEach(entry, "initial-dom-key-mismatch", entry.items);
      return;
    }
    return entry;
  };

  const registerEach = (node) => {
    if (node.getAttribute("data-ax-each-protocol") !== "ax-each/1") return;
    const rawSignal = node.getAttribute("data-ax-each-signal");
    if (!rawSignal) return;
    const signal = canonicalSignal(rawSignal);
    const type = node.getAttribute("data-ax-each-type") || "Unknown";
    const entry = prepareEach(node, signal, type);
    if (!entry) return;
    if (!types.has(signal)) types.set(signal, type);
    if (!state.has(signal)) state.set(signal, entry.items);
    if (!eachBindings.has(signal)) eachBindings.set(signal, []);
    eachBindings.get(signal).push(entry);
  };

  const writeSignal = (signal, value, source = "client", emit = true) => {
    signal = canonicalSignal(signal);
    const type = types.get(signal) || "String";
    const nextValue = castValue(value, type);
    if (!validateStateValueForType(nextValue, type)) {
      executorStats.rejectedEvents += 1;
      window.dispatchEvent(new CustomEvent("axonyx:state-value-rejected", {
        detail: { protocol: stateEventProtocol, signal, type, source, reason: "type-mismatch" },
      }));
      return state.get(signal);
    }
    state.set(signal, nextValue);
    (eachBindings.get(signal) || []).forEach((entry) => reconcileEach(entry, nextValue));
    (bindings.get(signal) || []).forEach((capability) => {
      writeDomCapability(capability, nextValue);
    });
    (readBindings.get(signal) || []).forEach((capability) => {
      writeDomCapability(capability, nextValue);
      capability.node.setAttribute("data-ax-state-source", source);
    });
    (conditions.get(signal) || []).forEach((entry) => updateCondition(entry, nextValue));
    (matches.get(signal) || []).forEach((entry) => updateMatch(entry, nextValue));
    new Set(expressions.get(signal) || []).forEach(updateExpression);
    persistStorageCapability(signal, nextValue, source);
    notifySubscribers(signal, nextValue, source);
    if (emit) emitPatch(signal, nextValue, source);
    return nextValue;
  };

  const setSignal = (signal, value, source = "client") => {
    return writeSignal(signal, value, source, true);
  };

  const applyLocalOperation = (op, type, current, operand) => {
    const operation = localOperationCode[op];
    const normalizedType = unwrapPublicType(type);
    const valueType = valueTypeCode(normalizedType);
    const wasmSupportsOperation = wasmExecutor
      && operation !== undefined
      && valueType !== undefined
      && wasmExecutor.ax_state_supports_operation(valueType, operation) === 1;
    if (wasmSupportsOperation) {
      if (numericTypes.has(normalizedType) && op !== "toggle") {
        const next = wasmExecutor.ax_state_apply_number(operation, Number(current), Number(operand));
        if (Number.isFinite(next) && (normalizedType !== "Int" || Number.isSafeInteger(next))) {
          executorStats.wasmOperations += 1;
          return next;
        }
      }
      if (normalizedType === "Bool" && (op === "set" || op === "toggle")) {
        const next = wasmExecutor.ax_state_apply_bool(
          operation,
          current ? 1 : 0,
          operand ? 1 : 0,
        ) >>> 0;
        if (next !== 0xffffffff) {
          executorStats.wasmOperations += 1;
          return next !== 0;
        }
      }
      if (stringLikeTypes.has(normalizedType) && op === "set" && wasmTextEncoder && wasmTextDecoder) {
        const bytes = wasmTextEncoder.encode(String(operand));
        const capacity = wasmExecutor.ax_state_string_buffer_capacity();
        const pointer = wasmExecutor.ax_state_string_buffer_ptr();
        if (bytes.length <= capacity && pointer + bytes.length <= wasmExecutor.memory.buffer.byteLength) {
          new Uint8Array(wasmExecutor.memory.buffer, pointer, bytes.length).set(bytes);
          const resultLength = wasmExecutor.ax_state_apply_string(operation, bytes.length) >>> 0;
          if (resultLength !== 0xffffffff && resultLength <= capacity) {
            const next = wasmTextDecoder.decode(
              new Uint8Array(wasmExecutor.memory.buffer, pointer, resultLength),
            );
            executorStats.wasmOperations += 1;
            return next;
          }
        }
      }
      if (valueType === 3 && op === "set") {
        const bytes = encodeStateValue(operand, normalizedType);
        const capacity = wasmExecutor.ax_state_value_buffer_capacity();
        const pointer = wasmExecutor.ax_state_value_buffer_ptr();
        if (bytes && bytes.length <= capacity
          && pointer + bytes.length <= wasmExecutor.memory.buffer.byteLength) {
          new Uint8Array(wasmExecutor.memory.buffer, pointer, bytes.length).set(bytes);
          const resultLength = wasmExecutor.ax_state_apply_value(operation, bytes.length) >>> 0;
          if (resultLength !== 0xffffffff && resultLength <= capacity) {
            const next = decodeStateValue(
              new Uint8Array(wasmExecutor.memory.buffer, pointer, resultLength),
            );
            if (next !== undefined) {
              executorStats.wasmOperations += 1;
              return next;
            }
          }
        }
      }
    }

    if (op === "set") {
      executorStats.fallbackOperations += 1;
      return operand;
    }
    if (op === "add") {
      executorStats.fallbackOperations += 1;
      return Number(current) + Number(operand);
    }
    if (op === "sub") {
      executorStats.fallbackOperations += 1;
      return Number(current) - Number(operand);
    }
    if (op === "toggle") {
      executorStats.fallbackOperations += 1;
      return !castValue(current, "Bool");
    }
    return undefined;
  };

  const stringByteLength = (value) => {
    if (wasmTextEncoder) return wasmTextEncoder.encode(value).length;
    if (typeof TextEncoder === "function") return new TextEncoder().encode(value).length;
    return undefined;
  };

  const validateStateEventPayload = (payload) => {
    if (!payload || typeof payload !== "object") return { ok: false, reason: "invalid-payload" };
    if (payload.protocol !== stateEventProtocol) return { ok: false, reason: "invalid-protocol" };
    if (!["click", "input", "change"].includes(payload.event)) {
      return { ok: false, reason: "unsupported-event" };
    }
    if (typeof payload.signal !== "string"
      || payload.signal.length === 0
      || payload.signal.length > maxStateEventSignalLength
      || /[\u0000-\u001f\u007f]/.test(payload.signal)) {
      return { ok: false, reason: "invalid-signal" };
    }
    const operations = operationsForType(payload.type);
    if (!operations) {
      return { ok: false, reason: "unsupported-type" };
    }
    if (!operations.has(payload.op)) {
      return { ok: false, reason: "unsupported-operation" };
    }
    const registeredType = types.get(payload.signal);
    if (registeredType && unwrapPublicType(registeredType) !== unwrapPublicType(payload.type)) {
      return { ok: false, reason: "signal-type-mismatch" };
    }
    if (!["literal", "value", "checked"].includes(payload.valueSource)) {
      return { ok: false, reason: "unsupported-value-source" };
    }
    if (payload.valueSource !== "literal" && !["input", "change"].includes(payload.event)) {
      return { ok: false, reason: "event-source-mismatch" };
    }
    if (payload.valueSource === "checked"
      && (unwrapPublicType(payload.type) !== "Bool" || typeof payload.value !== "boolean")) {
      return { ok: false, reason: "checked-type-mismatch" };
    }
    if (payload.valueSource === "value"
      && !(stringLikeTypes.has(unwrapPublicType(payload.type))
        || numericTypes.has(unwrapPublicType(payload.type)))) {
      return { ok: false, reason: "value-type-mismatch" };
    }

    const operand = castValue(payload.value, payload.type);
    const normalizedType = unwrapPublicType(payload.type);
    if (numericTypes.has(normalizedType) && !Number.isFinite(operand)) {
      return { ok: false, reason: "invalid-number" };
    }
    if (normalizedType === "Int" && !Number.isSafeInteger(operand)) {
      return { ok: false, reason: "invalid-int" };
    }
    if (stringLikeTypes.has(normalizedType)) {
      const bytes = stringByteLength(operand);
      if (bytes === undefined || bytes > maxStateEventStringBytes) {
        return { ok: false, reason: "string-too-large" };
      }
    } else if (valueTypeCode(normalizedType) === 3
      && (!validateStateValueForType(operand, normalizedType)
        || !encodeStateValue(operand, normalizedType))) {
      return { ok: false, reason: "invalid-structured-value" };
    }
    return { ok: true, operand };
  };

  const rejectStateEvent = (payload, reason) => {
    executorStats.rejectedEvents += 1;
    window.dispatchEvent(new CustomEvent("axonyx:state-event-rejected", {
      detail: {
        protocol: stateEventProtocol,
        reason,
        event: payload?.event,
        signal: payload?.signal,
        op: payload?.op,
        type: payload?.type,
      },
    }));
    return false;
  };

  const executeStateEventPayload = (payload) => {
    const validation = validateStateEventPayload(payload);
    if (!validation.ok) return rejectStateEvent(payload, validation.reason);
    const initial = castValue(payload.initial, payload.type);
    const current = state.has(payload.signal) ? state.get(payload.signal) : initial;
    if (payload.op === "set" && stateValuesEqual(current, validation.operand, payload.type)) {
      executorStats.dedupedEvents += 1;
      return true;
    }
    const next = applyLocalOperation(
      payload.op,
      payload.type,
      current,
      validation.operand,
    );
    if (next === undefined) return rejectStateEvent(payload, "executor-rejected");
    if (!types.has(payload.signal)) types.set(payload.signal, payload.type);
    setSignal(payload.signal, next, `event:${payload.event}`);
    return true;
  };

  const executeLocalEvent = (node, eventName, event) => {
    const prefix = `data-ax-on-${eventName}`;
    const rawSignal = node.getAttribute(`${prefix}-signal`);
    const op = node.getAttribute(`${prefix}-op`);
    if (!rawSignal || !op) return false;

    const signal = canonicalSignal(rawSignal);
    const type = node.getAttribute(`${prefix}-type`) || types.get(signal) || "String";
    const valueSource = node.getAttribute(`${prefix}-value-source`) || "literal";
    const target = event?.target;
    if (valueSource === "checked" && (!target || !("checked" in target))) {
      return rejectStateEvent({ event: eventName, signal, op, type }, "missing-checked-target");
    }
    if (valueSource === "value" && (!target || !("value" in target))) {
      return rejectStateEvent({ event: eventName, signal, op, type }, "missing-value-target");
    }
    const value = valueSource === "checked"
      ? !!target.checked
      : valueSource === "value"
        ? target.value
        : node.getAttribute(`${prefix}-value`);
    return executeStateEventPayload({
      protocol: node.getAttribute(`${prefix}-protocol`),
      event: eventName,
      signal,
      op,
      type,
      initial: node.getAttribute(`${prefix}-initial`),
      valueSource,
      value,
    });
  };

  const executeBoundEvent = (node, eventName) => {
    const signal = canonicalSignal(node.getAttribute("data-ax-signal"));
    const type = node.getAttribute("data-ax-state-type") || types.get(signal) || "String";
    const target = node.getAttribute("data-ax-bind") || "value";
    const valueSource = target === "checked" ? "checked" : "value";
    return executeStateEventPayload({
      protocol: node.getAttribute("data-ax-bind-protocol"),
      event: eventName,
      signal,
      op: "set",
      type,
      initial: readValue(node, target),
      valueSource,
      value: readValue(node, target),
    });
  };

  const applyPatch = (patch) => {
    if (!patch || !patch.signal) return undefined;
    const op = patch.op || "set";
    if (op !== "set") return undefined;
    return writeSignal(patch.signal, patch.value, patch.source || "patch", false);
  };

  const hydrateManifest = (manifest, source = "manifest") => {
    if (!manifest || !Array.isArray(manifest.files)) return 0;
    (manifest.types || []).forEach((schema) => {
      const hasFields = Array.isArray(schema?.fields);
      const hasLiterals = Array.isArray(schema?.literals)
        && schema.literals.length > 0
        && schema.literals.every((literal) => typeof literal === "string")
        && new Set(schema.literals).size === schema.literals.length;
      if (!schema || typeof schema.name !== "string" || (!hasFields && !hasLiterals)) return;
      if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(schema.name)) return;
      typeSchemas.set(schema.name, schema);
    });
    let count = 0;
    const pendingStorageCapabilities = [];
    manifest.files.forEach((file) => {
      (file.signals || []).forEach((signal) => {
        if (!signal || !signal.key) return;
        const meta = {
          key: signal.key,
          name: signal.name || "",
          scope: signal.scope || "",
          owner: signal.owner || "",
          ty: signal.ty || "String",
          file: file.file || "",
        };
        metadata.set(signal.key, meta);
        if (meta.name && !metadataByName.has(meta.name)) metadataByName.set(meta.name, signal.key);
        if (meta.ty && !types.has(signal.key)) types.set(signal.key, meta.ty);
        bindAlias(signal.key, signal.key);
        bindAlias(meta.name, signal.key);
        const component = meta.owner.startsWith("component:") ? meta.owner.slice("component:".length) : "";
        if (component && meta.name) bindAlias(`${component}.${meta.name}`, signal.key);
        const keyParts = String(signal.key).split(":");
        const index = keyParts[keyParts.length - 1] || "1";
        bindAlias(`root:${meta.name}:${index}`, signal.key);
        if (signal.persistence) {
          const capability = registerStorageCapability(signal.key, meta.ty, signal.persistence);
          if (capability) pendingStorageCapabilities.push(capability);
        }
        count += 1;
      });
    });
    rebindAliasedSignals();
    rebindPendingStorageWrites();
    registerReads();
    pendingStorageCapabilities.forEach(hydrateStorageCapability);
    settleStorageManifest();
    if (count > 0) {
      window.dispatchEvent(new CustomEvent("axonyx:state-manifest", {
        detail: { count, manifest, source },
      }));
    }
    return count;
  };

  const loadManifest = async (url = "/_ax/state/manifest.json") => {
    if (!window.fetch) {
      settleStorageManifest();
      return false;
    }
    try {
      const response = await fetch(url, {
        cache: "no-store",
        headers: stateRequestHeaders(),
      });
      if (!response.ok) {
        settleStorageManifest();
        return false;
      }
      const manifest = await response.json();
      return hydrateManifest(manifest, "manifest") > 0;
    } catch (_) {
      settleStorageManifest();
      return false;
    }
  };

  const hydrateSnapshot = (snapshot, source = "snapshot") => {
    if (!snapshot || !Array.isArray(snapshot.signals)) return 0;
    let count = 0;
    snapshot.signals.forEach((entry) => {
      if (!entry || !entry.key) return;
      const signal = canonicalSignal(entry.key);
      if (entry.ty && !types.has(signal)) types.set(signal, entry.ty);
      if (!hydratedStorageSignals.has(signal)) {
        writeSignal(signal, valueFromSnapshot(entry), source, false);
      }
      count += 1;
    });
    return count;
  };

  const loadSnapshot = async (url = "/_ax/state/snapshot.json") => {
    if (!window.fetch) return false;
    try {
      const response = await fetch(url, {
        cache: "no-store",
        headers: stateRequestHeaders(),
      });
      if (!response.ok) return false;
      const snapshot = await response.json();
      const count = hydrateSnapshot(snapshot, "snapshot");
      if (count > 0) {
        window.dispatchEvent(new CustomEvent("axonyx:state-snapshot", {
          detail: { url, count, snapshot },
        }));
      }
      return count > 0;
    } catch (_) {
      return false;
    }
  };

  const subscribe = (signal, listener) => {
    signal = canonicalSignal(signal);
    if (typeof listener !== "function") return () => {};
    if (!subscribers.has(signal)) subscribers.set(signal, new Set());
    subscribers.get(signal).add(listener);
    return () => subscribers.get(signal)?.delete(listener);
  };

  const describe = (signal) => {
    if (!signal) return undefined;
    signal = canonicalSignal(signal);
    const meta = metadata.get(signal);
    return {
      key: signal,
      value: state.get(signal),
      ty: types.get(signal) || meta?.ty || "String",
      meta,
      bindings: (bindings.get(signal) || []).length,
    };
  };

  const init = () => {
    document.querySelectorAll("[data-ax-signal]").forEach(register);
    registerReads();
    document.querySelectorAll("[data-ax-state-if-signal]").forEach(registerCondition);
    document.querySelectorAll("[data-ax-state-match-signal]").forEach(registerMatch);
    document.querySelectorAll("[data-ax-expression-protocol]").forEach(registerExpressions);
    document.querySelectorAll(eachRootSelector).forEach(registerEach);
  };

  document.addEventListener("input", (event) => {
    const node = event.target.closest("[data-ax-signal]");
    if (!node) return;
    if (node.hasAttribute("data-ax-on-input-signal")) return;
    executeBoundEvent(node, "input");
  });

  document.addEventListener("change", (event) => {
    const node = event.target.closest("[data-ax-signal]");
    if (!node) return;
    if (node.hasAttribute("data-ax-on-change-signal")) return;
    executeBoundEvent(node, "change");
  });

  ["click", "input", "change"].forEach((eventName) => {
    document.addEventListener(eventName, (event) => {
      const node = event.target.closest(`[data-ax-on-${eventName}-signal]`);
      if (node) executeLocalEvent(node, eventName, event);
    });
  });

  window.__axonyx = window.__axonyx || {};
  window.__axonyx.state = {
    version: 1,
    protocol: "ax-state/1",
    tabId,
    get: (signal) => state.get(canonicalSignal(signal)),
    set: setSignal,
    subscribe,
    applyPatch,
    hydrateManifest,
    loadManifest,
    hydrateSnapshot,
    loadSnapshot,
    meta: (signal) => metadata.get(canonicalSignal(signal)),
    manifest: () => Array.from(metadata.values()),
    types: () => Array.from(typeSchemas.values()),
    describe,
    capabilities: () => domCapabilityList.map(({ signal, target, type, role }) => ({
      protocol: domCapabilityProtocol,
      signal,
      target,
      type,
      role,
    })),
    storageCapabilities: () => storageCapabilityList.map(({ signal, type, scope, key }) => ({
      protocol: storageCapabilityProtocol,
      signal,
      type,
      scope,
      key,
    })),
    snapshot: () => Object.fromEntries(state.entries()),
    runtime: () => executorMode,
    eventProtocol: stateEventProtocol,
    dispatch: executeStateEventPayload,
    validateValue: validateStateValueForType,
    validateEventPayload: validateStateEventPayload,
    diagnostics: () => ({
      protocol: stateEventProtocol,
      executor: executorMode,
      wasmOperations: executorStats.wasmOperations,
      fallbackOperations: executorStats.fallbackOperations,
      rejectedEvents: executorStats.rejectedEvents,
      dedupedEvents: executorStats.dedupedEvents,
      domProtocol: domCapabilityProtocol,
      registeredDomCapabilities: executorStats.registeredDomCapabilities,
      appliedDomWrites: executorStats.appliedDomWrites,
      rejectedDomCapabilities: executorStats.rejectedDomCapabilities,
      rejectedDomWrites: executorStats.rejectedDomWrites,
      storageProtocol: storageCapabilityProtocol,
      registeredStorageCapabilities: executorStats.registeredStorageCapabilities,
      restoredStorageValues: executorStats.restoredStorageValues,
      persistedStorageValues: executorStats.persistedStorageValues,
      rejectedStorageCapabilities: executorStats.rejectedStorageCapabilities,
      rejectedStorageReads: executorStats.rejectedStorageReads,
      rejectedStorageWrites: executorStats.rejectedStorageWrites,
      queuedStorageWrites: executorStats.queuedStorageWrites,
      flushedStorageWrites: executorStats.flushedStorageWrites,
      expressionProtocol: "ax-expression/1",
      expressionEvaluations: executorStats.expressionEvaluations,
      rejectedExpressions: executorStats.rejectedExpressions,
      eachProtocol: "ax-each/1",
      reconciledEachLists: executorStats.reconciledEachLists,
      rejectedEachLists: executorStats.rejectedEachLists,
      eachRefreshesRequired: executorStats.eachRefreshesRequired,
    }),
    loadWasm: loadWasmExecutor,
  };
  window.__axonyx.applyPatch = applyPatch;
  window.__axonyxStateBridge = window.__axonyx.state;

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init, { once: true });
  } else {
    init();
  }
  (async () => {
    await loadWasmExecutor();
    await loadManifest();
    await loadSnapshot();
  })();
})();
</script>"##
}

fn render_html_attrs(head: &AxHead, locale: Option<&str>) -> String {
    let mut attrs = format!(" lang=\"{}\"", escape_html(locale.unwrap_or("en")));
    if let Some(theme) = &head.theme {
        attrs.push_str(" data-theme=\"");
        attrs.push_str(&escape_html(&head_expr_to_string(theme)));
        attrs.push('"');
    }
    attrs
}

fn render_head_html(head: &AxHead) -> String {
    let mut html = String::new();

    match &head.title {
        Some(title) => {
            html.push_str("<title>");
            html.push_str(&escape_html(&head_expr_to_string(title)));
            html.push_str("</title>");
        }
        None => html.push_str("<title>Axonyx Preview</title>"),
    }

    if head.theme_preflight {
        html.push_str(&render_theme_preflight_script(head));
    }

    for tag in &head.metas {
        html.push_str(&render_head_void_tag("meta", tag));
    }

    for tag in &head.links {
        html.push_str(&render_head_void_tag("link", tag));
    }

    for tag in &head.scripts {
        html.push_str(&render_head_script_tag(tag));
    }

    html
}

fn render_theme_preflight_script(head: &AxHead) -> String {
    let storage_key = head
        .theme_storage_key
        .as_ref()
        .map(head_expr_to_string)
        .unwrap_or_else(|| "axonyx-theme".to_string());
    let fallback_theme = head
        .theme
        .as_ref()
        .map(head_expr_to_string)
        .unwrap_or_else(|| "silver".to_string());

    format!(
        "<script>(function(){{try{{var k=\"{}\";var t=window.localStorage&&window.localStorage.getItem(k);if(!t)t=\"{}\";if(t)document.documentElement.setAttribute(\"data-theme\",t);}}catch(e){{}}}})();</script>",
        escape_js_string(&storage_key),
        escape_js_string(&fallback_theme)
    )
}

fn render_head_void_tag(tag: &str, head_tag: &AxHeadTag) -> String {
    let mut out = String::new();
    out.push('<');
    out.push_str(tag);
    push_head_attrs(head_tag, &mut out);
    out.push('>');
    out
}

fn render_head_script_tag(head_tag: &AxHeadTag) -> String {
    let mut out = String::new();
    out.push_str("<script");
    push_head_attrs(head_tag, &mut out);
    out.push_str("></script>");
    out
}

fn push_head_attrs(head_tag: &AxHeadTag, out: &mut String) {
    for attr in &head_tag.attrs {
        push_head_attr(attr, out);
    }
}

fn push_head_attr(attr: &AxProp, out: &mut String) {
    out.push(' ');
    out.push_str(&attr.name);
    out.push_str("=\"");
    out.push_str(&escape_html(&head_expr_to_string(&attr.value)));
    out.push('"');
}

fn head_expr_to_string(expr: &AxExpr) -> String {
    match expr {
        AxExpr::String(value) => value.clone(),
        AxExpr::Number(value) => value.to_string(),
        AxExpr::Float(value) => value.get().to_string(),
        AxExpr::Bool(value) => value.to_string(),
        AxExpr::List(items) => {
            let items = items
                .iter()
                .map(head_expr_to_string)
                .collect::<Vec<_>>()
                .join(", ");
            format!("[{items}]")
        }
        AxExpr::Object(fields) => {
            let fields = fields
                .iter()
                .map(|(name, value)| format!("{name}: {}", head_expr_to_string(value)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{{fields}}}")
        }
        AxExpr::Identifier(value) => value.clone(),
        AxExpr::Unary { op, expr } => {
            format!(
                "{}{}",
                head_unary_op_to_string(*op),
                head_expr_to_string(expr)
            )
        }
        AxExpr::Binary { op, left, right } => format!(
            "{} {} {}",
            head_expr_to_string(left),
            head_binary_op_to_string(*op),
            head_expr_to_string(right)
        ),
        AxExpr::Index { object, index } => format!(
            "{}[{}]",
            head_index_object_expr_to_string(object),
            head_expr_to_string(index)
        ),
        AxExpr::Member { object, property } => {
            format!("{}.{}", head_expr_to_string(object), property)
        }
        AxExpr::OptionalMember { object, property } => {
            format!("{}?.{}", head_expr_to_string(object), property)
        }
        AxExpr::Call { path, args } => {
            let args = args
                .iter()
                .map(head_expr_to_string)
                .collect::<Vec<_>>()
                .join(", ");
            format!("{}({args})", path.join("."))
        }
    }
}

fn head_index_object_expr_to_string(expr: &AxExpr) -> String {
    let value = head_expr_to_string(expr);
    if head_index_object_needs_grouping(expr) {
        format!("({value})")
    } else {
        value
    }
}

fn head_index_object_needs_grouping(expr: &AxExpr) -> bool {
    matches!(expr, AxExpr::Binary { .. } | AxExpr::Unary { .. })
}

fn head_unary_op_to_string(op: AxUnaryOp) -> &'static str {
    match op {
        AxUnaryOp::Not => "!",
        AxUnaryOp::Neg => "-",
    }
}

fn head_binary_op_to_string(op: AxBinaryOp) -> &'static str {
    match op {
        AxBinaryOp::Add => "+",
        AxBinaryOp::Sub => "-",
        AxBinaryOp::Mul => "*",
        AxBinaryOp::Div => "/",
        AxBinaryOp::Rem => "%",
        AxBinaryOp::Eq => "==",
        AxBinaryOp::Ne => "!=",
        AxBinaryOp::Gt => ">",
        AxBinaryOp::Ge => ">=",
        AxBinaryOp::Lt => "<",
        AxBinaryOp::Le => "<=",
        AxBinaryOp::In => "in",
        AxBinaryOp::And => "&&",
        AxBinaryOp::Or => "||",
        AxBinaryOp::Fallback => "??",
    }
}

fn render_node(node: &AxNode, out: &mut String) {
    match node {
        AxNode::Text(text) => out.push_str(&escape_html(text)),
        AxNode::RawHtml(html) => out.push_str(html),
        AxNode::Element {
            tag,
            attrs,
            children,
        } => {
            out.push('<');
            out.push_str(tag);
            for attr in attrs {
                push_attr(attr, out);
            }
            out.push('>');
            if *tag == "form"
                && attrs
                    .iter()
                    .any(|attr| attr.name == "method" && attr.value.eq_ignore_ascii_case("post"))
                && attrs.iter().any(|attr| {
                    attr.name == "action" && attr.value.starts_with("/__axonyx/action?")
                })
            {
                out.push_str(crate::csrf_http::FORM_MARKER);
            }
            for child in children {
                render_node(child, out);
            }
            out.push_str("</");
            out.push_str(tag);
            out.push('>');
        }
    }
}

fn push_attr(attr: &Attribute, out: &mut String) {
    out.push(' ');
    out.push_str(attr.name);
    out.push_str("=\"");
    out.push_str(&escape_html(&attr.value));
    out.push('"');
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn escape_js_string(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('<', "\\u003c")
}

fn preview_styles() -> &'static str {
    r#"
        :root {
            color-scheme: dark;
            --ax-bg: #091019;
            --ax-surface: #0f1826;
            --ax-surface-2: #142132;
            --ax-border: rgba(163, 182, 207, 0.18);
            --ax-border-strong: rgba(163, 182, 207, 0.28);
            --ax-text: #f3f6fb;
            --ax-text-soft: #d7dfeb;
            --ax-text-muted: #99aabc;
            --ax-link: #c8a8ff;
            --ax-cyan: #88d5ff;
            --ax-card-shadow:
                0 0 0 1px rgba(163, 182, 207, 0.08),
                inset 0 1px 0 rgba(255, 255, 255, 0.03),
                0 14px 30px rgba(0, 0, 0, 0.28);
            --ax-card-surface:
                radial-gradient(circle at top left, rgba(120, 155, 220, 0.1), transparent 42%),
                linear-gradient(180deg, rgba(16, 27, 42, 0.98), rgba(7, 16, 25, 0.98));
        }

        * { box-sizing: border-box; }

        body {
            margin: 0;
            min-height: 100vh;
            font-family: "Segoe UI", Inter, sans-serif;
            background: var(--ax-bg);
            color: var(--ax-text);
        }

        [data-ax-root="page"] {
            min-height: 100vh;
            padding: 48px 20px 72px;
        }

        .ax-container {
            width: min(100% - 2rem, 88rem);
            margin: 0 auto;
        }

        .ax-container[data-max="sm"] { max-width: 42rem; }
        .ax-container[data-max="md"] { max-width: 56rem; }
        .ax-container[data-max="lg"] { max-width: 72rem; }
        .ax-container[data-max="xl"] { max-width: 88rem; }

        .ax-grid {
            display: grid;
        }

        .ax-grid[data-cols="1"] { grid-template-columns: 1fr; }
        .ax-grid[data-cols="2"] { grid-template-columns: repeat(2, minmax(0, 1fr)); }
        .ax-grid[data-cols="3"] { grid-template-columns: repeat(3, minmax(0, 1fr)); }
        .ax-grid[data-cols="4"] { grid-template-columns: repeat(4, minmax(0, 1fr)); }
        .ax-grid[data-cols="5"] { grid-template-columns: repeat(5, minmax(0, 1fr)); }
        .ax-grid[data-cols="6"] { grid-template-columns: repeat(6, minmax(0, 1fr)); }

        .ax-grid[data-gap="sm"] { gap: 0.75rem; }
        .ax-grid[data-gap="md"] { gap: 1rem; }
        .ax-grid[data-gap="lg"] { gap: 1.5rem; }
        .ax-grid[data-gap="xl"] { gap: 2rem; }

        .ax-card {
            padding: 24px;
            border-radius: 24px;
            border: 1px solid var(--ax-border);
            background: var(--ax-card-surface);
            box-shadow: var(--ax-card-shadow);
        }

        .ax-card[data-recipe="hero-card"] {
            padding: 32px;
        }

        .ax-card__title {
            margin: 0 0 0.85rem;
            color: var(--ax-text);
            font-size: clamp(1.5rem, 2vw, 2.15rem);
            line-height: 1.05;
            font-weight: 800;
            letter-spacing: -0.03em;
        }

        .ax-copy {
            margin: 0 0 0.85rem;
            color: var(--ax-text-soft);
            font-size: 1rem;
            line-height: 1.55;
        }

        .ax-copy[data-tone="lead"] {
            font-size: 1.06rem;
            line-height: 1.6;
            color: var(--ax-text);
        }

        .ax-copy[data-tone="eyebrow"] {
            color: var(--ax-cyan);
            font-size: 0.82rem;
            font-weight: 700;
            text-transform: uppercase;
            letter-spacing: 0.14em;
        }

        .ax-copy[data-tone="muted"] {
            color: var(--ax-text-muted);
            font-size: 0.95rem;
        }

        a {
            color: var(--ax-link);
            text-decoration: underline;
            text-underline-offset: 0.14em;
        }

        .ax-button {
            display: inline-flex;
            align-items: center;
            justify-content: center;
            min-height: 44px;
            padding: 0 16px;
            border: 0;
            border-radius: 999px;
            background: color-mix(in srgb, var(--ax-cyan) 80%, white);
            color: #082032;
            font-weight: 700;
        }

        .docs-nav {
            display: flex;
            flex-wrap: wrap;
            gap: 0.75rem 1rem;
        }

        [data-recipe="app-shell"] {
            display: grid;
            gap: 1.25rem;
        }

        [data-recipe="hello-shell"] {
            gap: 1.5rem;
        }

        [data-recipe="app-frame"] {
            gap: 1.25rem;
        }

        img {
            max-width: 100%;
            height: auto;
        }

        .ax-card > *:last-child,
        .ax-copy:last-child {
            margin-bottom: 0;
        }

        @media (max-width: 900px) {
            .ax-grid[data-cols="2"],
            .ax-grid[data-cols="3"],
            .ax-grid[data-cols="4"],
            .ax-grid[data-cols="5"],
            .ax-grid[data-cols="6"] {
                grid-template-columns: 1fr;
            }
        }

        @media (prefers-reduced-motion: no-preference) {
            .ax-card,
            .ax-copy,
            .ax-button,
            a {
                transition:
                    transform 180ms ease,
                    border-color 180ms ease,
                    color 180ms ease,
                    background-color 180ms ease;
            }
        }

        .ax-card__title,
        .ax-copy[data-tone="lead"] {
            margin-bottom: 14px;
        }

        .ax-form {
            display: grid;
            gap: 12px;
            margin-top: 12px;
        }

        .ax-input,
        .ax-textarea {
            width: 100%;
            padding: 14px 16px;
            border-radius: 16px;
            border: 1px solid var(--ax-border);
            background: rgba(15, 23, 42, 0.72);
            color: var(--ax-text);
            font: inherit;
        }

        .ax-textarea {
            min-height: 128px;
            resize: vertical;
        }
    "#
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use axonyx_core::compile_pipeline;

    use super::*;

    #[test]
    fn preview_inputs_preserve_finite_float_values() {
        let from_text = coerce_preview_input_value("ratio", "f64", "0.625".to_string())
            .expect("finite decimal input should coerce");
        let from_default =
            coerce_preview_default_input_value("ratio", "f64", &AxRustExpr::new("0.625_f64"))
                .expect("lowered Float default should evaluate");

        assert!(matches!(from_text, AxValue::Float(value) if value.get() == 0.625));
        assert!(matches!(from_default, AxValue::Float(value) if value.get() == 0.625));
        assert!(coerce_preview_input_value("ratio", "f64", "NaN".to_string()).is_err());
    }

    #[test]
    fn renders_compiled_page_ast_with_fresh_loader_values() {
        let document = parse_ax_auto(
            r#"page Posts() {
data posts = loadPosts()
return ASX {
  <Each items={posts} as="post">
    <article>{post.title}</article>
  </Each>
}
}"#,
        )
        .expect("page should parse");
        let document_json = serde_json::to_string(&document).expect("document should serialize");
        let loader_values = BTreeMap::from([(
            compiled_loader_call_key("loadPosts", &[]),
            json!([{ "title": "Fresh from compiled loader" }]),
        )]);

        let html = render_compiled_page_fragment(
            &document_json,
            &[],
            "/posts",
            &BTreeMap::new(),
            &loader_values,
        )
        .expect("compiled page should render");

        assert!(html.starts_with("<main"));
        assert!(html.contains("data-ax-root=\"page\""));
        assert!(html.contains("Fresh from compiled loader"));
    }

    #[test]
    fn renders_compiled_head_metadata_from_page_bindings() {
        let layout = r#"import { Shell } from "./Shell"
page Layout() {
  const title = "Outer layout"
  return ASX {
    <Head>
      <Title>{title}</Title>
      <Meta name="outer" content={title} />
      <Link rel="stylesheet" href="/site.css" />
    </Head>
    <Shell><main><Slot /></main></Shell>
  }
}"#;
        let inner_layout = r#"page Inner() {
  const title = "Inner layout"
  return ASX {
    <Head>
      <Title>{title}</Title>
      <Meta name="inner" content={title} />
    </Head>
    <section><Slot /></section>
  }
}"#;
        let shell = r#"component Shell() {
  return ASX {
    <div class="shell"><Slot /></div>
  }
}"#;
        let page = r#"page Story() {
  data story = loadStory()
  const title = story.title + " | Legura"
  return ASX {
    <Head>
      <Title>{title}</Title>
      <Meta name="description" content={story.description} />
      <Link rel="canonical" href={story.canonical} />
    </Head>
    <article>{story.title}</article>
  }
}"#;
        let document = compose_compiled_page_document(&[layout, inner_layout], page).unwrap();
        let document_json = serde_json::to_string(&document).unwrap();
        for canonical in [json!("https://example.test/posts/story"), json!(null)] {
            let values = BTreeMap::from([(
                compiled_loader_call_key("loadStory", &[]),
                json!({ "title": "Fish & Chips", "description": "A \"quoted\" <story>", "canonical": canonical }),
            )]);
            let html = render_compiled_page_document(
                &document_json,
                &[("./Shell", shell)],
                "/posts/story",
                &BTreeMap::new(),
                &values,
                None,
            )
            .unwrap();
            let (head, body) = html.split_once("</head>").unwrap();
            assert!(head.contains("<title>Fish &amp; Chips | Legura</title>"));
            assert_eq!(head.matches("<title>").count(), 1);
            assert!(head.contains("content=\"A &quot;quoted&quot; &lt;story&gt;\""));
            let outer = head
                .find("<meta name=\"outer\" content=\"Outer layout\">")
                .unwrap();
            let inner = head
                .find("<meta name=\"inner\" content=\"Inner layout\">")
                .unwrap();
            let description = head.find("<meta name=\"description\"").unwrap();
            assert!(outer < inner && inner < description);
            assert!(head.contains("href=\"/site.css\""));
            assert_eq!(head.contains("rel=\"canonical\""), !canonical.is_null());
            if let Some(canonical) = canonical.as_str() {
                assert!(head.contains(&format!("href=\"{canonical}\"")));
            }
            assert!(!body.contains("rel=\"canonical\""));
            assert!(body.contains("<article>Fish &amp; Chips</article>"));
            assert!(!body.contains("ax-scoped-head"));
        }
    }

    #[test]
    fn renders_compiled_page_ast_with_distinct_parameterized_loader_calls() {
        let document = parse_ax_auto(
            r#"page Posts() {
data first = loadPost(params.first)
data second = loadPost("second")
return ASX { <><Copy>{first.title}</Copy><Copy>{second.title}</Copy></> }
}"#,
        )
        .expect("page should parse");
        let document_json = serde_json::to_string(&document).expect("document should serialize");
        let loader_values = BTreeMap::from([
            (
                compiled_loader_call_key("loadPost", &[json!("first")]),
                json!({ "title": "First result" }),
            ),
            (
                compiled_loader_call_key("loadPost", &[json!("second")]),
                json!({ "title": "Second result" }),
            ),
        ]);

        let html = render_compiled_page_fragment(
            &document_json,
            &[],
            "/posts/first",
            &BTreeMap::from([("first".to_string(), "first".to_string())]),
            &loader_values,
        )
        .expect("compiled parameterized page should render");

        assert!(html.contains("First result"));
        assert!(html.contains("Second result"));
    }

    #[test]
    fn builds_render_plan_from_ir() {
        let ir = compile_pipeline(r#"db.posts.all() |> layout.Grid(3) |> Card()"#)
            .expect("pipeline should compile");
        let plan = execute(&ir);

        assert_eq!(plan.source, "posts");
        assert_eq!(plan.layout.kind, "grid");
        assert_eq!(plan.layout.columns, 3);
        assert_eq!(plan.view.component, "Card");
    }

    #[test]
    fn builds_render_plan_from_json() {
        let ir = compile_pipeline(r#"db.users.all() |> layout.Grid(2) |> ProfileCard()"#)
            .expect("pipeline should compile");
        let ir_json = serde_json::to_string(&ir).expect("serialize");
        let plan = execute_json(&ir_json).expect("json execution should work");

        assert_eq!(plan.source, "users");
        assert_eq!(plan.layout.columns, 2);
        assert_eq!(plan.view.component, "ProfileCard");
    }

    #[test]
    fn extracts_route_hooks_from_backend_handler_plan() {
        let document = parse_backend_ax(
            r#"
route GET "/api/admin"
  before Auth.session
  before Security.headers
  after Cache.noStore
  return json("ok")
"#,
        )
        .expect("backend source should parse");
        let plan = lower_backend_document(&document).expect("backend source should lower");

        let hooks = route_hooks_from_handler_plan(&plan.handlers[0]);

        assert_eq!(
            hooks,
            vec![
                server::AxRouteHook::new(server::AxMiddlewarePhase::Before, "Auth.session"),
                server::AxRouteHook::new(server::AxMiddlewarePhase::Before, "Security.headers"),
                server::AxRouteHook::new(server::AxMiddlewarePhase::After, "Cache.noStore"),
            ]
        );
    }

    #[test]
    fn previews_static_ax_page_as_html_document() {
        let html = preview_ax_page(
            r#"
page Home
  Container max: "xl", recipe: "hello-shell"
    Card title: "Hello Axonyx", recipe: "hero-card"
      Copy tone: "lead" -> "A Rust-first page preview."
      Button tone: "primary" -> "Edit app/page.ax"
"#,
        )
        .expect("preview should render");

        assert!(html.contains("<!DOCTYPE html>"));
        assert!(html.contains("Hello Axonyx"));
        assert!(html.contains("data-recipe=\"hero-card\""));
        assert!(html.contains("Edit app/page.ax"));
        assert!(html.contains("class=\"ax-container\""));
        assert!(html.contains("class=\"ax-card__title\""));
    }

    #[test]
    fn csrf_placeholders_only_target_local_post_action_forms() {
        for (method, action, expected) in [
            ("post", "/__axonyx/action?path=%2F&name=Save", true),
            ("get", "/__axonyx/action?path=%2F&name=Save", false),
            (
                "post",
                "https://other.test/__axonyx/action?name=Save",
                false,
            ),
            ("post", "/external", false),
        ] {
            let source = format!("page Home() {{\n return ASX {{\n <form method=\"{method}\" action=\"{action}\"><button>Save</button></form>\n }}\n}}");
            let html = preview_ax_page(&source).unwrap();
            assert_eq!(html.contains(crate::csrf_http::FORM_MARKER), expected);
        }
    }

    #[test]
    fn previews_static_ax_page_as_streaming_html_response() {
        let response = preview_ax_page_stream_response(
            r#"
page Home
<Container max="xl">
  <Card title="Stream Ready">
    <Copy>Chunked preview path</Copy>
  </Card>
</Container>
"#,
        )
        .expect("streaming preview should render");

        assert_eq!(response.status, 200);
        assert_eq!(response.content_type, "text/html; charset=utf-8");
        assert!(response.body.is_streaming());

        let chunks = response.body.chunks_iter().collect::<Vec<_>>();
        assert!(chunks.len() >= 4);

        let html = chunks
            .iter()
            .map(|chunk| String::from_utf8_lossy(chunk))
            .collect::<String>();

        assert!(html.contains("<!DOCTYPE html>"));
        assert!(html.contains("Stream Ready"));
        assert!(html.contains("Chunked preview path"));
        assert!(html.contains("</body></html>"));
    }

    #[test]
    fn builds_route_definition_from_ax_page_source() {
        let route = ax_page_route_definition(
            "GET",
            "/",
            r#"
page Home
<Container max="xl">
  <Card title="Route Page">
    <Copy>Served through AxRouteDefinition</Copy>
  </Card>
</Container>
"#,
        )
        .expect("page route should build");

        assert!(route.matches(&server::AxHttpRequest::new("GET", "/")));

        let response = route.handle(server::AxHttpRequest::new("GET", "/"), None);

        assert_eq!(response.status, 200);
        assert!(response.body.is_streaming());

        let html = String::from_utf8(response.body.into_bytes()).expect("HTML should be UTF-8");
        assert!(html.contains("Route Page"));
        assert!(html.contains("Served through AxRouteDefinition"));
    }

    #[test]
    fn builds_route_definition_from_ax_page_with_layout_and_loaders() {
        let store = AxPreviewStore::default();
        let route = ax_page_route_definition_with_backend(
            "GET",
            "/blog",
            &[r#"
page Docs
  Container max: "xl", recipe: "docs-shell"
    Copy tone: "eyebrow" -> "Docs Layout"
    Slot
"#],
            &[r#"
loader PostsList
  data posts = db.posts.all()
    where status = "published"
    limit 1
  return posts
"#],
            &[],
            r#"
page Blog
<Each item="post" in={load PostsList}>
  <Card title={post.title}>
    <Copy>{post.excerpt}</Copy>
  </Card>
</Each>
"#,
            "/blog",
            &store,
        )
        .expect("page route with backend context should build");

        let response = route.handle(server::AxHttpRequest::new("GET", "/blog"), None);

        assert_eq!(response.status, 200);
        assert!(response.body.is_streaming());

        let html = String::from_utf8(response.body.into_bytes()).expect("HTML should be UTF-8");
        assert!(html.contains("Docs Layout"));
        assert!(html.contains("data-recipe=\"docs-shell\""));
        assert!(html.contains("Hello Axonyx"));
        assert!(html.contains("A fast page rendered from .ax"));
    }

    #[test]
    fn previews_jsx_like_ax_page_as_html_document() {
        let html = preview_ax_page(
            r#"
page Home
<Head>
  <Title>{"Hello Axonyx"}</Title>
  <Theme>silver</Theme>
  <Meta name="description" content="Docs without bloat" />
</Head>
<Container max="xl">
  <Card title="Runtime V2">
    <Copy>Body from JSX-like .ax</Copy>
  </Card>
</Container>
"#,
        )
        .expect("jsx-like preview should render");

        assert!(html.contains("<title>Hello Axonyx</title>"));
        assert!(html.contains("data-theme=\"silver\""));
        assert!(html.contains("<meta name=\"description\" content=\"Docs without bloat\">"));
        assert!(html.contains("Runtime V2"));
        assert!(html.contains("Body from JSX-like .ax"));
    }

    #[test]
    fn preview_stream_resolves_head_without_emitting_null_tags() {
        let html = preview_ax_page(
            r#"page Preview() {
  const title = "Preview & details"
  return ASX {
    <Head>
      <Title>{title}</Title>
      <Meta name="description" content={null} />
      <Link rel="canonical" href={null} />
    </Head>
    <article>{title}</article>
  }
}"#,
        )
        .unwrap();
        assert!(html.contains("<title>Preview &amp; details</title>"));
        assert!(!html.contains("name=\"description\""));
        assert!(!html.contains("rel=\"canonical\""));
        assert!(html.contains("<article>Preview &amp; details</article>"));
    }

    #[test]
    fn preview_nested_layout_resolves_metadata_from_the_page_scope() {
        let html = preview_ax_route_stream_response_with_backend_and_imports(
            &[r#"page Layout() {
  const title = "Layout"
  return ASX {
    <Head><Title>{title}</Title></Head>
    <section><Slot /></section>
  }
}"#],
            &[],
            &[],
            r#"page Story() {
  const title = "Story & notes"
  return ASX {
    <Head><Title>{title}</Title></Head>
    <article>{title}</article>
  }
}"#,
            "/story",
            &AxPreviewStore::default(),
            &|_: &str| None,
        )
        .unwrap();
        let body = String::from_utf8(html.body.into_bytes()).unwrap();
        assert!(body.contains("<title>Story &amp; notes</title>"));
        assert!(!body.contains("<title>Layout</title>"));
        assert!(body.contains("<section><article>Story &amp; notes</article></section>"));
    }

    #[test]
    fn theme_preflight_script_renders_before_head_links() {
        let html = preview_ax_page(
            r#"
page Home
<Head>
  <Title>Theme Test</Title>
  <Theme default="silver" storageKey="axonyx-site-theme" preflight />
  <Link rel="stylesheet" href="/css/site.css" />
</Head>
<Copy>Body</Copy>
"#,
        )
        .expect("theme preflight preview should render");

        let script_index = html
            .find("localStorage.getItem(k)")
            .expect("preflight script should read storage");
        let link_index = html
            .find("<link rel=\"stylesheet\" href=\"/css/site.css\">")
            .expect("stylesheet link should render");

        assert!(html.contains("var k=\"axonyx-site-theme\""));
        assert!(html.contains("if(!t)t=\"silver\""));
        assert!(script_index < link_index);
    }

    #[test]
    fn preview_injects_behavior_runtime_only_when_behavior_hooks_exist() {
        let static_html = preview_ax_page(
            r#"
page Home
<Button>Plain</Button>
"#,
        )
        .expect("static preview should render");

        assert!(!static_html.contains("data-ax-runtime=\"behavior\""));

        let interactive_html = preview_ax_page(
            r##"
page Home
<Button behavior="toggle" behaviorTarget="#menu">Menu</Button>
<nav id="menu" hidden="true">Links</nav>
"##,
        )
        .expect("interactive preview should render");

        assert!(interactive_html.contains("data-ax-behavior=\"toggle\""));
        assert!(interactive_html.contains("data-ax-behavior-target=\"#menu\""));
        assert!(interactive_html.contains("data-ax-runtime=\"behavior\""));
        assert!(interactive_html.contains("window.__axonyxBehaviorRuntime"));
        assert!(interactive_html.contains("aria-controls"));
        assert!(interactive_html.contains("DOMContentLoaded"));

        let themed_html = preview_ax_page(
            r##"
page Home
<select data-ax-behavior="theme" data-ax-theme-storage-key="demo-theme">
  <option value="silver">Silver</option>
  <option value="bronze">Bronze</option>
  <option value="gold">Gold</option>
</select>
"##,
        )
        .expect("theme behavior preview should render");

        assert!(themed_html.contains("data-ax-behavior=\"theme\""));
        assert!(themed_html.contains("data-ax-theme-storage-key=\"demo-theme\""));
        assert!(themed_html.contains("allowedThemes"));
        assert!(themed_html.contains("localStorage.setItem"));
    }

    #[test]
    fn preview_injects_state_bridge_only_when_signal_hooks_exist() {
        let static_html = preview_ax_page(
            r#"
page Home
<input value="silver" />
"#,
        )
        .expect("static preview should render");

        assert!(!static_html.contains("data-ax-runtime=\"state-bridge\""));

        let state_html = preview_ax_page(
            r#"
page Home
<input data-ax-signal="root:theme:1" data-ax-bind="value" value="silver" />
<span data-ax-signal="root:theme:1" data-ax-bind="text">silver</span>
"#,
        )
        .expect("state bridge preview should render");

        assert!(state_html.contains("data-ax-signal=\"root:theme:1\""));
        assert!(state_html.contains("data-ax-bind=\"value\""));
        assert!(state_html.contains("data-ax-runtime=\"state-bridge\""));
        assert!(state_html.contains("axonyx:state-patch"));
        assert!(state_html.contains("axonyx:state-change"));
        assert!(state_html.contains("window.__axonyx.state"));
        assert!(state_html.contains("protocol: \"ax-state/1\""));
        assert!(state_html.contains("tabId"));
        assert!(state_html.contains("axonyx:tab-id"));
        assert!(state_html.contains("X-Axonyx-State-Protocol"));
        assert!(state_html.contains("X-Axonyx-Tab"));
        assert!(state_html.contains("applyPatch"));
        assert!(state_html.contains("hydrateManifest"));
        assert!(state_html.contains("validateStateValueForType"));
        assert!(state_html.contains("typeSchemas.set(schema.name, schema)"));
        assert!(state_html.contains("types: () => Array.from(typeSchemas.values())"));
        assert!(state_html.contains("loadManifest"));
        assert!(state_html.contains("/_ax/state/manifest.json"));
        assert!(state_html.contains("axonyx:state-manifest"));
        assert!(state_html.contains("hydrateSnapshot"));
        assert!(state_html.contains("loadSnapshot"));
        assert!(state_html.contains("/_ax/state/snapshot.json"));
        assert!(state_html.contains("axonyx:state-snapshot"));
        assert!(state_html.contains("canonicalSignal"));
        assert!(state_html.contains("componentSignalAlias"));
        assert!(state_html.contains("aliases.get(`${component}.${name}`)"));
        assert!(state_html.contains("rebindAliasedSignals"));
        assert!(state_html.contains("bindAlias(`${component}.${meta.name}`, signal.key)"));
        assert!(state_html.contains("bindAlias(`root:${meta.name}:${index}`, signal.key)"));
        assert!(state_html.contains("meta: (signal) => metadata.get(canonicalSignal(signal))"));
        assert!(state_html.contains("manifest: () => Array.from(metadata.values())"));
        assert!(state_html.contains("describe"));
        assert!(state_html.contains("bindings: (bindings.get(signal) || []).length"));
        assert!(state_html.contains("subscribe"));
        assert!(state_html.contains("window.__axonyxStateBridge"));
        assert!(state_html.contains(AX_STATE_WASM_PATH));
        assert!(state_html.contains("ax_state_apply_number"));
        assert!(state_html.contains("ax_state_apply_bool"));
        assert!(state_html.contains("ax_state_apply_string"));
        assert!(state_html.contains("ax_state_supports_operation"));
        assert!(state_html.contains("exports.ax_state_abi_version?.() !== 3"));
        assert!(state_html.contains("exports.ax_state_apply_value"));
        assert!(state_html.contains("runtime: () => executorMode"));
        assert!(state_html.contains("stateEventProtocol = \"ax-state-event/1\""));
        assert!(state_html.contains("domCapabilityProtocol = \"ax-dom-capability/1\""));
        assert!(state_html.contains("registerDomCapability"));
        assert!(state_html.contains("writeDomCapability"));
        assert!(state_html.contains("axonyx:dom-capability-rejected"));
        assert!(state_html.contains("capabilities: () => domCapabilityList.map"));
        assert!(state_html.contains("storageCapabilityProtocol = \"ax-storage-capability/1\""));
        assert!(state_html.contains("storageValueProtocol = \"ax-storage-value/1\""));
        assert!(state_html.contains("registerStorageCapability"));
        assert!(state_html.contains("restoreStorageCapability"));
        assert!(state_html.contains("persistStorageCapability"));
        assert!(state_html.contains("pendingStorageWrites"));
        assert!(state_html.contains("rebindPendingStorageWrites"));
        assert!(state_html.contains("hydrateStorageCapability"));
        assert!(state_html.contains("queuedStorageWrites: executorStats.queuedStorageWrites"));
        assert!(state_html.contains("flushedStorageWrites: executorStats.flushedStorageWrites"));
        assert!(state_html.contains("axonyx:storage-capability-rejected"));
        assert!(state_html.contains("axonyx:storage-value-rejected"));
        assert!(state_html.contains("storageCapabilities: () => storageCapabilityList.map"));
        assert!(state_html.contains("validateStateEventPayload"));
        assert!(state_html.contains("axonyx:state-event-rejected"));
        assert!(state_html.contains("if (node.hasAttribute(\"data-ax-on-input-signal\")) return"));
        assert!(state_html.contains("diagnostics: () => ({"));
        assert!(state_html.contains("wasmOperations: executorStats.wasmOperations"));
        assert!(state_html.contains("rejectedEvents: executorStats.rejectedEvents"));
        assert!(state_html.contains("dedupedEvents: executorStats.dedupedEvents"));
        assert!(state_html.contains(
            "payload.op === \"set\" && stateValuesEqual(current, validation.operand, payload.type)"
        ));
    }

    #[test]
    fn bundled_state_executor_is_a_wasm_v2_module() {
        let bytes = ax_state_wasm_bytes();

        assert!(bytes.starts_with(b"\0asm"));
        assert_eq!(&bytes[4..8], &[1, 0, 0, 0]);
    }

    #[test]
    fn preview_injects_state_bridge_for_named_state_reads() {
        let html = preview_ax_page(
            r#"
page Home

<span data-ax-state-name="packageVersions">Loading...</span>
"#,
        )
        .expect("named state read preview should render");

        assert!(html.contains("data-ax-state-name=\"packageVersions\""));
        assert!(html.contains("data-ax-runtime=\"state-bridge\""));
        assert!(html.contains("metadataByName"));
        assert!(html.contains("readBindings"));
        assert!(html.contains("registerRead"));
        assert!(html.contains("data-ax-state-key"));
        assert!(html.contains("data-ax-state-source"));
    }

    #[test]
    fn preview_lowers_state_signal_syntax_into_bridge_metadata() {
        let html = preview_ax_page(
            r#"
page Home

state theme = "silver"
state count: Number = 0

<input bind:value={theme} />
<span bind:text={theme}>{theme}</span>
<input bind:value={count} />
"#,
        )
        .expect("state syntax preview should render");

        assert!(html.contains("data-ax-signal=\"root:theme:1\""));
        assert!(html.contains("data-ax-bind=\"value\""));
        assert!(html.contains("data-ax-state-type=\"String\""));
        assert!(html.contains("data-ax-dom-protocol=\"ax-dom-capability/1\""));
        assert!(html.contains("data-ax-dom-write=\"value\""));
        assert!(html.contains("value=\"silver\""));
        assert!(html.contains("data-ax-bind=\"text\""));
        assert!(html.contains("data-ax-dom-write=\"text\""));
        assert!(html.contains(">silver</span>"));
        assert!(html.contains("data-ax-state-type=\"Number\""));
        assert!(html.contains("value=\"0\""));
        assert!(html.contains("data-ax-runtime=\"state-bridge\""));
        assert!(html.contains("castValue"));
    }

    #[test]
    fn preview_lowers_local_state_events_without_inline_javascript() {
        let html = preview_ax_page(
            r#"
page Counter() {
  state count: Number = 0

  return ASX {
    <>
      <Button on:click={count += 1}>Increase</Button>
      <Copy>{count}</Copy>
    </>
  }
}
"#,
        )
        .expect("local state event preview should render");

        assert!(html.contains("data-ax-on-click-signal=\"root:count:1\""));
        assert!(html.contains("data-ax-on-click-op=\"add\""));
        assert!(html.contains("data-ax-on-click-value=\"1\""));
        assert!(html.contains("data-ax-signal=\"root:count:1\""));
        assert!(html.contains("data-ax-bind=\"text\""));
        assert!(html.contains("executeLocalEvent"));
        assert!(!html.contains("onclick="));
    }

    #[test]
    fn preview_compiles_reactive_expressions_for_wasm_evaluation() {
        let html = preview_ax_page(
            r#"
page Counter() {
  state count: Number = 2
  state limit: Number = 5

  return ASX {
    <>
      <button on:click={count += 1}>Increase</button>
      <Copy>{count * 2}</Copy>
      <button disabled={count >= limit}>Locked</button>
    </>
  }
}
"#,
        )
        .expect("reactive expression preview should render");

        assert!(html.contains("<ax-expression"));
        assert!(html.contains("data-ax-expression-protocol=\"ax-expression/1\""));
        assert!(html.contains("data-ax-expression-0-target=\"text\""));
        assert!(html.contains("data-ax-expression-0-target=\"boolean:disabled\""));
        assert!(html.contains("data-ax-expression-0-program="));
        assert!(html.contains("data-ax-expression-0-signals="));
        assert!(html.contains("exports.ax_state_evaluate_expression"));
        assert!(html.contains("registerExpressions"));
        assert!(!html.contains("disabled=\"false\""));
    }

    #[test]
    fn preview_inlines_pure_functions_into_wasm_reactive_expressions() {
        let html = preview_ax_page(
            r#"
page Counter() {
  state count: Int = 2
  state limit: Int = 5
  fn double(value: Int) = value * 2
  fn reached(value: Int, maximum: Int) = value >= maximum

  return ASX {
    <>
      <button on:click={count += 1}>Increase</button>
      <Copy>{double(count)}</Copy>
      <button disabled={reached(count, limit)}>Locked</button>
    </>
  }
}
"#,
        )
        .expect("pure reactive function preview should render");

        assert!(html.contains(">4</ax-expression>"));
        assert!(html.contains("data-ax-expression-0-target=\"text\""));
        assert!(html.contains("data-ax-expression-0-target=\"boolean:disabled\""));
        assert!(html.contains("data-ax-expression-0-signals="));
        assert!(html.contains("exports.ax_state_evaluate_expression"));
        assert!(!html.contains("disabled=\"false\""));
    }

    #[test]
    fn preview_renders_reactive_collection_literals_for_server_and_wasm() {
        let html = preview_ax_page(
            r#"
page CollectionProbe() {
  state count: Int = 2
  state limit: Int = 3
  return ASX {
    <>
      <Copy>{count in [1, 2, 3]}</Copy>
      <button disabled={({active: count >= limit}).active}>Locked</button>
    </>
  }
}
"#,
        )
        .expect("reactive collection preview should render");

        assert!(html.contains(">true</ax-expression>"));
        assert!(html.contains("data-ax-expression-0-target=\"text\""));
        assert!(html.contains("data-ax-expression-0-target=\"boolean:disabled\""));
        assert!(html.contains("3203001f"));
        assert!(html.contains("33010006000000616374697665"));
        assert!(html.contains("exports.ax_state_evaluate_expression"));
        assert!(!html.contains("disabled=\"false\""));
    }

    #[test]
    fn preview_emits_keyed_each_ownership_protocol_for_state_lists() {
        let html = preview_ax_page(
            r#"
page Posts() {
  state posts = [{ id: "first", title: "Hello" }, { id: "second", title: "World" }]
  return ASX {
    <Each items={posts} as="post" key={post.id}>
      <Copy>{post.title}</Copy>
    </Each>
  }
}
"#,
        )
        .expect("keyed state each preview should render");

        assert!(html.contains("<ax-state-each"));
        assert!(html.contains("data-ax-each-protocol=\"ax-each/1\""));
        assert!(html.contains("data-ax-each-signal=\"root:posts:1\""));
        assert!(html.contains("data-ax-each-key-path=\"id\""));
        assert!(html.contains("data-ax-each-key-kind=\"string\""));
        assert!(html.contains("data-ax-each-key=\"first\""));
        assert!(html.contains("data-ax-each-key-id=\"string:first\""));
        assert!(html.contains("data-ax-each-key=\"second\""));
        assert!(html.contains("data-ax-each-render-protocol=\"ax-each-render/1\""));
        assert!(html.contains("data-ax-each-render-status=\"ready\""));
        assert!(html.contains("data-ax-each-render-target=\"text\""));
        assert!(html.contains("data-ax-each-render-path=\"title\""));
        assert!(html.contains("ax_state_reconcile_keys"));
        assert!(html.contains("axonyx:each-refresh-required"));
        assert!(html.contains("Hello"));
        assert!(html.contains("World"));
    }

    #[test]
    fn preview_preserves_state_dependent_if_branches_for_local_updates() {
        let html = preview_ax_page(
            r#"
page Counter() {
  state count: Number = 0
  return ASX {
    <If when={count > 5}>
      <Badge>High value</Badge>
      <Else><Copy>Low value</Copy></Else>
    </If>
  }
}
"#,
        )
        .expect("state condition preview should render");

        assert!(html.contains("data-ax-state-if-signal=\"root:count:1\""));
        assert!(html.contains("data-ax-state-if-op=\"gt\""));
        assert!(html.contains("data-ax-state-if-value=\"5\""));
        assert!(html.contains("data-ax-state-if-branch=\"then\""));
        assert!(html.contains("data-ax-state-if-branch=\"else\""));
        assert!(html.contains("High value"));
        assert!(html.contains("Low value"));
        assert!(html.contains("registerCondition"));
    }

    #[test]
    fn preview_preserves_state_dependent_match_branches_for_local_updates() {
        let html = preview_ax_page(
            r#"
page ThemePreview() {
  type Theme = "silver" | "bronze" | "gold"
  state theme: Theme = "silver"
  return ASX {
    <>
      <Button on:click={theme = "gold"}>Gold</Button>
      <Match value={theme}>
        <Case is="silver"><Copy>Silver preview</Copy></Case>
        <Case is="bronze"><Copy>Bronze preview</Copy></Case>
        <Case is="gold"><Copy>Gold preview</Copy></Case>
        <Default><Copy>Custom preview</Copy></Default>
      </Match>
    </>
  }
}
"#,
        )
        .expect("state match preview should render");

        assert!(html.contains("data-ax-state-match-signal=\"root:theme:1\""));
        assert!(html.contains("data-ax-state-match-type=\"Theme\""));
        assert!(html.contains("data-ax-state-match-literals="));
        assert!(html.contains("data-ax-state-match-value=\"silver\""));
        assert!(html.contains("data-ax-state-match-value=\"gold\""));
        assert!(html.contains("data-ax-state-match-branch=\"default\""));
        assert!(html.contains("Silver preview"));
        assert!(html.contains("Gold preview"));
        assert!(html.contains("updateMatch"));
        assert!(html.contains("registerMatch"));
    }

    #[test]
    fn previews_jsx_like_mixed_children_and_fragment_without_wrapper() {
        let html = preview_ax_page(
            r#"
page Home
<>
  <p>
    Hello <strong>Axonyx</strong>
  </p>
</>
"#,
        )
        .expect("mixed children preview should render");

        assert!(html.contains("<p>Hello<strong>Axonyx</strong></p>"));
        assert!(!html.contains("data-component=\"Fragment\""));
    }

    #[test]
    fn previews_html_primitive_as_raw_content() {
        let html = preview_ax_page(
            r#"
page Home

<Html content={"<h2>Rendered markdown</h2><p>Safe build output</p>"} />
"#,
        )
        .expect("html primitive should render");

        assert!(html.contains(
            "<div class=\"ax-html\"><h2>Rendered markdown</h2><p>Safe build output</p></div>"
        ));
        assert!(!html.contains("&lt;h2&gt;Rendered markdown&lt;/h2&gt;"));
    }

    #[test]
    fn previews_jsx_like_each_and_if_controls() {
        let html = preview_ax_route_with_loaders(
            &[],
            &[r#"
loader PostsList
  data posts = db.posts.all()
    where status = "published"
    order created_at desc
    limit 2
  return posts
"#],
            r#"
page Posts
<If when={false}>
  <Copy>Hidden</Copy>
</If>
<Each item="post" in={load PostsList}>
  <Card title={post.title}>
    <Copy>{post.excerpt}</Copy>
  </Card>
</Each>
"#,
        )
        .expect("jsx-like control preview should render");

        assert!(!html.contains("Hidden"));
        assert!(html.contains("Hello Axonyx"));
        assert!(html.contains("Docs Without Bloat"));
        assert!(!html.contains("Draft Preview"));
    }

    #[test]
    fn previews_jsx_like_else_and_empty_controls() {
        let html = preview_ax_route_with_loaders(
            &[],
            &[r#"
loader EmptyPosts
  data posts = db.posts.all()
    where status = "archived"
  return posts
"#],
            r#"
page Posts
<If when={false}>
  <Copy>Visible when true</Copy>
  <Else>
    <Copy>Else branch</Copy>
  </Else>
</If>
<Each item="post" in={load EmptyPosts}>
  <Card title={post.title} />
  <Empty>
    <Copy>No posts yet</Copy>
  </Empty>
</Each>
"#,
        )
        .expect("jsx-like else and empty preview should render");

        assert!(html.contains("Else branch"));
        assert!(html.contains("No posts yet"));
        assert!(!html.contains("Visible when true"));
    }

    #[test]
    fn previews_imported_component_with_resolution_metadata() {
        let html = preview_ax_page(
            r#"
import { Card as SiteCard } from "@/ui"

page Home
<SiteCard title="Hello import" />
"#,
        )
        .expect("imported component preview should render");

        assert!(html.contains("data-import-source=\"@/ui\""));
        assert!(html.contains("data-import-name=\"Card\""));
        assert!(html.contains("data-import-local=\"SiteCard\""));
    }

    #[test]
    fn previews_imported_component_from_resolved_source() {
        let resolver = |source: &str| match source {
            "@axonyx/ui/foundry/SectionCard.ax" => Some(
                r#"
page SectionCard
<Card title={title}>
  <Slot />
</Card>
"#
                .to_string(),
            ),
            _ => None,
        };

        let html = preview_ax_page_with_imports(
            r#"
import { SectionCard } from "@axonyx/ui/foundry/SectionCard.ax"

page Home
<SectionCard title="Imported title">
  <Copy>Imported body</Copy>
</SectionCard>
"#,
            &resolver,
        )
        .expect("resolved imported component preview should render");

        assert!(html.contains("Imported title"));
        assert!(html.contains("Imported body"));
        assert!(!html.contains("data-import-source"));
    }

    #[test]
    fn previews_layout_and_page_as_one_html_document() {
        let html = preview_ax_app(
            Some(
                r#"
page RootLayout
  theme "bronze"
  Container max: "xl", recipe: "app-shell"
    Copy tone: "eyebrow" -> "Axonyx Layout"
    Slot
"#,
            ),
            r#"
page Home
  Card title: "Hello Axonyx"
    Copy -> "Page content"
"#,
        )
        .expect("layout preview should render");

        assert!(html.contains("Axonyx Layout"));
        assert!(html.contains("Hello Axonyx"));
        assert!(html.contains("Page content"));
        assert!(html.contains("data-ax-page=\"Home\""));
        assert!(html.contains("<html lang=\"en\" data-theme=\"bronze\">"));
        assert!(!html.contains("data-component=\"Slot\""));
    }

    #[test]
    fn appends_page_when_layout_has_no_slot() {
        let html = preview_ax_app(
            Some(
                r#"
page RootLayout
  Copy -> "Layout only"
"#,
            ),
            r#"
page Home
  Copy -> "Page body"
"#,
        )
        .expect("layout without slot should still render");

        assert!(html.contains("Layout only"));
        assert!(html.contains("Page body"));
    }

    #[test]
    fn previews_route_with_nested_layouts() {
        let html = preview_ax_route(
            &[
                r#"
page RootLayout
  Container max: "xl", recipe: "app-shell"
    Copy tone: "eyebrow" -> "Root Layout"
    Slot
"#,
                r#"
page DocsLayout
  Card title: "Docs Shell"
    Slot
"#,
            ],
            r#"
page DocsHome
  Copy -> "Nested page"
"#,
        )
        .expect("route preview should render");

        assert!(html.contains("Root Layout"));
        assert!(html.contains("Docs Shell"));
        assert!(html.contains("Nested page"));
        assert!(html.contains("data-ax-page=\"DocsHome\""));
    }

    #[test]
    fn preview_form_result_applies_only_to_the_matching_native_form() {
        let form = form_result::AxFormResult::validation(
            "Validate",
            "/forms",
            &json!({"email": "Use <valid> email"}),
        )
        .unwrap();
        let request = server::AxHttpRequest::new("GET", "/forms");
        let html = preview_ax_route_with_form_result_and_imports(
            &[], &[], &[],
            r#"page Forms() { return ASX {
              <form action="/__axonyx/action?path=%2Fforms&name=Validate"><input name="email" /><span data-ax-field-error="email"></span></form>
              <form action="/__axonyx/action?path=%2Fforms&name=Other"><input name="email" /><span data-ax-field-error="email"></span></form>
            } }"#,
            &request, &BTreeMap::new(), None, &form, &AxPreviewStore::default(), &|_: &str| None,
        ).unwrap();
        assert_eq!(html.matches("aria-invalid=\"true\"").count(), 1);
        assert!(html.contains("Use &lt;valid&gt; email"));
        assert!(!html.contains("Use <valid> email"));
    }

    #[test]
    fn preview_loader_guards_deny_before_returning_private_data() {
        for (fallback, status) in [("error(\"private policy\")", 401), ("forbidden()", 403)] {
            let loader = format!("query loadPrivate() {{\n  require Auth.subject else {fallback}\n  return \"private data\"\n}}");
            let error = preview_ax_route_with_loaders(
                &[],
                &[&loader],
                "page Private() { data secret = loadPrivate()\n return ASX { <p>{secret}</p> } }",
            )
            .unwrap_err();
            assert!(
                matches!(error, PreviewError::AccessDenied { status: actual } if actual == status),
                "{error:?}"
            );
        }
        let html = preview_ax_route_with_loaders(
            &[],
            &["query loadPublic() {\n  require true else forbidden()\n  return \"public data\"\n}"],
            "page Public() { data result = loadPublic()\n return ASX { <p>{result}</p> } }",
        )
        .unwrap();
        assert!(html.contains("public data"));
    }

    #[test]
    fn preview_loader_redirect_guard_has_typed_local_target() {
        let error = preview_ax_route_with_loaders(
            &[],
            &["query loadPrivate() {\n  require Auth.subject else redirect(\"/login\")\n  return \"private data\"\n}"],
            "page Private() { data secret = loadPrivate()\n return ASX { <p>{secret}</p> } }",
        )
        .unwrap_err();
        assert!(
            matches!(error, PreviewError::PageRedirect { location, status } if location == "/login" && status == 302)
        );
    }

    #[test]
    fn preview_not_found_guards_preserve_the_http_rejection() {
        let error = preview_ax_route_with_loaders(
            &[],
            &["query loadMissing() {\n  require false else notFound()\n  return \"unreachable\"\n}"],
            "page Missing() { data value = loadMissing()\n return ASX { <p>{value}</p> } }",
        )
        .unwrap_err();
        assert!(matches!(error, PreviewError::NotFound));
        let rejection = eval_preview_action_error_fallback_with_functions(
            Some(&AxReturnPlan::NotFound),
            &BTreeMap::new(),
            &backend::AxEnv::default(),
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(rejection.status, 404);
    }

    #[test]
    fn previews_route_loader_data_inside_page() {
        let html = preview_ax_route_with_loaders(
            &[],
            &[r#"
loader PostsList
  data posts = db.posts.all()
    where status = "published"
    order created_at desc
    limit 2
  return posts
"#],
            r#"
page Posts
  data posts = load PostsList
  Grid cols: 2
    each post in posts
      Card title: post.title
        Copy -> post.excerpt
"#,
        )
        .expect("route loader preview should render");

        assert!(html.contains("Hello Axonyx"));
        assert!(html.contains("Docs Without Bloat"));
        assert!(!html.contains("Draft Preview"));
    }

    #[test]
    fn previews_query_function_data_inside_page() {
        let html = preview_ax_route_with_loaders(
            &[],
            &[r#"
query loadPosts() -> Post[]
  data posts = db.posts.all()
    where status = "published"
    order created_at desc
    limit 6
  return posts
"#],
            r#"
page Posts
  data posts = loadPosts()
  Grid cols: 2
    each post in posts
      Card title: post.title
        Copy -> post.excerpt
"#,
        )
        .expect("query function preview should render");

        assert!(html.contains("Hello Axonyx"));
        assert!(html.contains("Docs Without Bloat"));
        assert!(!html.contains("Draft Preview"));
    }

    #[test]
    fn previews_typed_join_with_qualified_filter() {
        let store = AxPreviewStore::default()
            .with_collection(
                "posts",
                vec![
                    AxValue::record([
                        ("id", AxValue::Number(10)),
                        ("title", AxValue::from("Compiler")),
                        ("author_id", AxValue::Number(1)),
                    ]),
                    AxValue::record([
                        ("id", AxValue::Number(11)),
                        ("title", AxValue::from("Runtime")),
                        ("author_id", AxValue::Number(2)),
                    ]),
                ],
            )
            .with_collection(
                "authors",
                vec![
                    AxValue::record([("id", AxValue::Number(1)), ("name", AxValue::from("Ada"))]),
                    AxValue::record([("id", AxValue::Number(2)), ("name", AxValue::from("Grace"))]),
                ],
            );
        let html = preview_ax_route_with_backend(
            &[],
            &[r#"
query loadPosts() -> Post[]
  data posts = db.posts.join(db.authors, { author_id: id }).where({ "authors.name": "Ada" }).all()
  return posts
"#],
            &[],
            r#"
page Posts
  data posts = loadPosts()
  each post in posts
    Copy -> post.title
"#,
            "/posts",
            &store,
        )
        .expect("typed join preview should render");

        assert!(html.contains("Compiler"));
        assert!(!html.contains("Runtime"));
    }

    #[test]
    fn previews_query_function_with_call_arguments() {
        let html = preview_ax_route_with_loaders(
            &[],
            &[r#"
query loadPosts(status: String) -> Post[]
  data posts = db.posts.all()
    where status = input.status
    order created_at desc
  return posts
"#],
            r#"
page Posts
  data status = "draft"
  data posts = loadPosts(status)
  Grid cols: 2
    each post in posts
      Card title: post.title
        Copy -> post.excerpt
"#,
        )
        .expect("query function with arguments should render");

        assert!(html.contains("Draft Preview"));
        assert!(!html.contains("Hello Axonyx"));
        assert!(!html.contains("Docs Without Bloat"));
    }

    #[test]
    fn previews_query_function_first_result_with_route_params() {
        let store = AxPreviewStore::default();
        let html = preview_ax_route_with_request_context(
            &[],
            &[r#"
query loadPost(slug: String) -> Post? {
  return db.posts.first()
    .where({ slug: input.slug })
}
"#],
            &[],
            r#"
page Post
  data post = loadPost(params.slug)
  Copy -> post.title
  Copy -> post.excerpt
"#,
            "/posts/hello-axonyx",
            &BTreeMap::from([("slug".to_string(), "hello-axonyx".to_string())]),
            &store,
        )
        .expect("single-record query function should render");

        assert!(html.contains("Hello Axonyx"));
        assert!(html.contains("A fast page rendered from .ax with almost no JavaScript."));
        assert!(!html.contains("Docs Without Bloat"));
        assert!(!html.contains("Draft Preview"));
    }

    #[test]
    fn previews_pure_backend_function_data_inside_page() {
        let html = preview_ax_route_with_loaders(
            &[],
            &[r#"
fn normalizeStatus(status: String) -> String
  return status
"#],
            r#"
page Status
  data status = normalizeStatus("draft")
  Copy -> status
"#,
        )
        .expect("pure function preview should render");

        assert!(html.contains("draft"));
    }

    #[test]
    fn previews_query_function_with_pure_backend_helper() {
        let html = preview_ax_route_with_loaders(
            &[],
            &[r#"
fn normalizeStatus(status: String) -> String
  data normalized = status
  return normalized

query loadPosts(status: String) -> Post[]
  data normalized = normalizeStatus(input.status)
  data posts = db.posts.all()
    where status = normalized
    order created_at desc
  return posts
"#],
            r#"
page Posts
  data posts = loadPosts("draft")
  Grid cols: 2
    each post in posts
      Card title: post.title
        Copy -> post.excerpt
"#,
        )
        .expect("query function with pure helper should render");

        assert!(html.contains("Draft Preview"));
        assert!(!html.contains("Hello Axonyx"));
        assert!(!html.contains("Docs Without Bloat"));
    }

    #[test]
    fn previews_function_shaped_page_with_query_data() {
        let html = preview_ax_route_with_loaders(
            &[],
            &[r#"
query loadPosts() -> Post[]
  data posts = db.posts.all()
    where status = "published"
    order created_at desc
    limit 6
  return posts
"#],
            r#"
page Posts() {
  type Post {
    title: String
    excerpt?: String
  }

  data posts: List<Post> = loadPosts()

  return ASX {
    <Grid cols={2}>
      <Each items={posts} as="post">
        <Card title={post.title}>
          <Copy>{post?.excerpt}</Copy>
        </Card>
      </Each>
    </Grid>
  }
}
"#,
        )
        .expect("function-shaped page preview should render");

        assert!(html.contains("Hello Axonyx"));
        assert!(html.contains("Docs Without Bloat"));
        assert!(!html.contains("Draft Preview"));
    }

    #[test]
    fn previews_content_collection_loader_data_inside_page() {
        let store = AxPreviewStore::default().with_collection(
            "docs",
            vec![AxValue::record([
                ("slug", AxValue::from("getting-started")),
                ("path", AxValue::from("content/docs/getting-started.md")),
                ("title", AxValue::from("Getting Started")),
            ])],
        );
        let html = preview_ax_route_with_backend(
            &[],
            &[r#"
loader DocsList
  data docs = Content.Collection("docs")
    order slug asc
  return docs
"#],
            &[],
            r#"
page Docs
  data docs = load DocsList
  each doc in docs
    Card title: doc.title
      Copy -> doc.path
"#,
            "/docs",
            &store,
        )
        .expect("content collection preview should render");

        assert!(html.contains("Getting Started"));
        assert!(html.contains("content/docs/getting-started.md"));
    }

    #[test]
    fn previews_route_action_endpoint_inside_form() {
        let store = AxPreviewStore::default();
        let html = preview_ax_route_with_backend(
            &[],
            &[r#"
loader PostsList
  data posts = db.posts.all()
  return posts
"#],
            &[r#"
action CreatePost
  input:
    title: string
    excerpt: string

  insert "posts"
    title: input.title
    excerpt: input.excerpt

  revalidate "/posts"
  return ok
"#],
            r#"
page Posts
  form method: "post", action: action CreatePost
    Button type: "submit", tone: "primary" -> "Create"
"#,
            "/posts",
            &store,
        )
        .expect("action endpoint should render");

        assert!(html.contains("/__axonyx/action?path=%2Fposts&amp;name=CreatePost"));
        assert!(html.contains("type=\"submit\""));
        assert!(html.contains("data-ax-runtime=\"actions\""));
        assert!(html.contains("application/ax-patch+json"));
        assert!(html.contains("__ax_patch"));
        assert!(html.contains("__ax_protocol"));
        assert!(html.contains("__ax_tab"));
        assert!(html.contains("X-Axonyx-State-Protocol"));
        assert!(html.contains("X-Axonyx-Tab"));
        assert!(html.contains("new URLSearchParams(formData)"));
        assert!(html.contains("application/x-www-form-urlencoded;charset=UTF-8"));
        assert!(html.contains("syncActionStatus"));
        assert!(html.contains("setActionState"));
        assert!(html.contains("setActionPending"));
        assert!(html.contains("data-ax-disabled-before-pending"));
        assert!(html.contains("aria-busy"));
        assert!(html.contains("axonyx:action-start"));
        assert!(html.contains("data-ax-action-state\") === \"pending"));
        assert!(html.contains("status.hidden = !active"));
        assert!(html.contains("aria-live"));
        assert!(html.contains("refreshes"));
        assert!(html.contains("/__axonyx/data"));
        assert!(html.contains("application/ax-data+json"));
        assert!(html.contains("applyDataRefresh"));
        assert!(html.contains("const refreshed = await refreshDataBindings"));
        assert!(html.contains("axonyx:query-refresh"));
        assert!(html.contains("axonyx:query-invalidate"));
        assert!(html.contains("axonyx:data-refresh"));
        assert!(html.contains("axonyx:data-refresh-error"));
        assert!(html.contains("axonyx:dom-refresh"));
        assert!(html.contains(
            "if (!refreshed && (patches.length === 0 || !canApplyPatches) && payload?.redirect)"
        ));
        assert!(!html.contains("if (refreshes.length === 0 &&"));
        assert!(html.contains("application/ax-error+json"));
        assert!(html.contains("setActionState(form, \"error\")"));
        assert!(html.contains("uploadWithProgress"));
        assert!(html.contains("typeof XMLHttpRequest === \"function\""));
        assert!(html.contains("axonyx:upload-start"));
        assert!(html.contains("axonyx:upload-progress"));
        assert!(html.contains("axonyx:upload-complete"));
        assert!(html.contains("axonyx:upload-error"));
        assert!(html.contains("data-ax-upload-percent"));
    }

    #[test]
    fn previews_jsx_action_form_with_patch_hidden_input() {
        let store = AxPreviewStore::default();
        let html = preview_ax_route_with_backend(
            &[],
            &[],
            &[r#"
action SetTheme
  input:
    theme: string

  patch theme = input.theme
  return ok
"#],
            r#"
page Home

<ActionForm name="SetTheme">
  <select name="theme">
    <option value="silver">Silver</option>
    <option value="gold">Gold</option>
  </select>
  <ActionStatus state="pending">Saving theme...</ActionStatus>
  <ActionStatus state="complete">Theme saved.</ActionStatus>
  <ActionStatus state="error">Theme could not be saved.</ActionStatus>
  <ActionProgress />
  <Button type="submit">Apply</Button>
</ActionForm>
"#,
            "/",
            &store,
        )
        .expect("jsx action form should render");

        assert!(html.contains("<form"));
        assert!(html.contains("class=\"ax-form\""));
        assert!(html.contains("method=\"post\""));
        assert!(html.contains("/__axonyx/action?path=%2F&amp;name=SetTheme"));
        assert!(html.contains("name=\"__ax_patch\""));
        assert!(html.contains("value=\"1\""));
        assert!(html.contains("class=\"ax-action-status\""));
        assert!(html.contains("data-state=\"pending\""));
        assert!(html.contains("Saving theme..."));
        assert!(html.contains("class=\"ax-action-progress\""));
        assert!(html.contains("data-ax-action-progress=\"true\""));
        assert!(html.contains("aria-hidden=\"true\""));
        assert!(html.contains("<progress"));
        assert!(html.contains("data-ax-runtime=\"actions\""));
    }

    #[test]
    fn preview_action_mutates_store_and_redirects() {
        let mut store = AxPreviewStore::default();
        let result = execute_preview_action_sources(
            &[r#"
action CreatePost
  input:
    title: string
    excerpt: string

  insert "posts"
    title: input.title
    excerpt: input.excerpt

  revalidate "/posts"
  return ok
"#],
            "CreatePost",
            &BTreeMap::from([
                ("title".to_string(), "Axonyx Forms".to_string()),
                (
                    "excerpt".to_string(),
                    "Route-local actions now mutate preview data.".to_string(),
                ),
            ]),
            &mut store,
        )
        .expect("action should execute");

        assert_eq!(result.redirect_to.as_deref(), Some("/posts"));
        assert!(result.redirect_fallback);

        let html = preview_ax_route_with_backend(
            &[],
            &[r#"
loader PostsList
  data posts = db.posts.all()
  return posts
"#],
            &[r#"
action CreatePost
  input:
    title: string
    excerpt: string

  insert "posts"
    title: input.title
    excerpt: input.excerpt

  revalidate "/posts"
  return ok
"#],
            r#"
page Posts
  data posts = load PostsList
  each post in posts
    Copy -> post.title
"#,
            "/posts",
            &store,
        )
        .expect("page should render with mutated store");

        assert!(html.contains("Axonyx Forms"));
    }

    #[cfg(feature = "storage")]
    #[test]
    fn preview_action_saves_multipart_file_through_named_capability() {
        let root = std::env::temp_dir().join(format!(
            "axonyx-preview-storage-action-{}",
            std::process::id()
        ));
        let storage =
            storage::AxCapabilityStorage::open("media", &root, 1024).expect("storage should open");
        let mut registry = storage::AxStorageRegistry::new();
        registry.register(storage).expect("storage should register");

        let mut request = server::AxHttpRequest::new("POST", "/__axonyx/action");
        request.multipart = Some(server::AxMultipartForm {
            fields: BTreeMap::new(),
            files: BTreeMap::from([(
                "image".to_string(),
                vec![server::AxIncomingFile {
                    field_name: "image".to_string(),
                    file_name: "photo.png".to_string(),
                    content_type: Some("image/png".to_string()),
                    bytes: b"axonyx-image".to_vec(),
                }],
            )]),
        });

        let mut store = AxPreviewStore::default();
        let result = execute_preview_action_request_sources_with_storage(
            &[r#"
action UploadImage(image: File) -> FileRef {
  data saved = Storage.save("media", input.image)
  return json(saved)
}
"#],
            "UploadImage",
            &request,
            &registry,
            &mut store,
        )
        .expect("storage action should execute");
        let value = preview_value_to_json(&result.value);

        assert_eq!(value["storage"], "media");
        assert_eq!(value["file_name"], "photo.png");
        assert_eq!(value["content_type"], "image/png");
        assert_eq!(value["size"], 12);
        assert_eq!(value["id"].as_str().map(str::len), Some(64));

        drop(registry);
        std::fs::remove_dir_all(root).expect("storage should clean up");
    }

    #[test]
    fn preview_action_transaction_commits_all_mutations_and_invalidations() {
        let mut store = AxPreviewStore::default()
            .with_collection("posts", Vec::new())
            .with_collection("audit", Vec::new());

        let result = execute_preview_action_sources(
            &[r#"
action publishPost(title: string) {
  transaction {
    db.posts.insert({ title: input.title, status: "published" })
    db.audit.insert({ event: "post.published" })
  }
  return ok()
}
"#],
            "publishPost",
            &BTreeMap::from([("title".to_string(), "Atomic Axonyx".to_string())]),
            &mut store,
        )
        .expect("transaction should execute");

        assert_eq!(store.collection_items("posts").len(), 1);
        assert_eq!(store.collection_items("audit").len(), 1);
        assert_eq!(result.invalidations.len(), 2);
        assert_eq!(result.invalidations[0].target, "posts");
        assert_eq!(result.invalidations[1].target, "audit");
    }

    #[test]
    fn preview_action_transaction_does_not_commit_before_all_values_are_valid() {
        let mut store = AxPreviewStore::default()
            .with_collection("posts", Vec::new())
            .with_collection("audit", Vec::new());

        let error = execute_preview_action_sources(
            &[r#"
action publishPost(title: string) {
  transaction {
    db.posts.insert({ title: input.title })
    db.audit.insert({ event: missingHelper() })
  }
  return ok()
}
"#],
            "publishPost",
            &BTreeMap::from([("title".to_string(), "Must roll back".to_string())]),
            &mut store,
        )
        .expect_err("invalid transaction value should fail");

        assert!(error.to_string().contains("missingHelper"));
        assert!(store.collection_items("posts").is_empty());
        assert!(store.collection_items("audit").is_empty());
    }

    #[test]
    fn production_action_runtime_writes_to_sqlite_instead_of_preview_store() {
        let path = std::env::temp_dir().join(format!(
            "axonyx-action-runtime-{}-{}.sqlite",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("time should move forward")
                .as_nanos()
        ));
        let connection = rusqlite::Connection::open(&path).expect("sqlite database should open");
        connection
            .execute(
                "create table posts (id integer primary key, title text not null)",
                [],
            )
            .expect("posts table should create");
        drop(connection);

        let env = backend::AxEnv::new()
            .with_secret("db_dialect", "sqlite")
            .with_secret("db_url", path.to_string_lossy());
        let runtime = backend::runtime_from_env(env).expect("database runtime should initialize");
        let mut store = AxPreviewStore::default();
        let preview_count = store.collection_items("posts").len();

        execute_preview_action_sources_with_runtime(
            &[r#"
action CreatePost
  input:
    title: string

  insert posts
    title: input.title
  return ok
"#],
            "CreatePost",
            &BTreeMap::from([("title".to_string(), "Stored in SQLite".to_string())]),
            &runtime,
            &mut store,
        )
        .expect("production action should execute");

        let connection = rusqlite::Connection::open(&path).expect("sqlite database should reopen");
        let title: String = connection
            .query_row("select title from posts", [], |row| row.get(0))
            .expect("inserted post should exist");
        assert_eq!(title, "Stored in SQLite");
        assert_eq!(store.collection_items("posts").len(), preview_count);

        drop(connection);
        std::fs::remove_file(path).expect("sqlite database should clean up");
    }

    #[test]
    fn preview_action_explicit_redirect_wins_over_revalidation() {
        let source = r#"
action Save(destination: String) {
  revalidate "/posts"
  return redirect(input.destination)
}
"#;
        let result = execute_preview_action_sources(
            &[source],
            "Save",
            &BTreeMap::from([("destination".into(), "/posts/new".into())]),
            &mut AxPreviewStore::default(),
        )
        .expect("action should return an explicit redirect");
        assert_eq!(result.redirect_to.as_deref(), Some("/posts/new"));
        assert!(!result.redirect_fallback);
        assert_eq!(result.invalidations.len(), 1);
    }

    #[test]
    fn preview_action_collects_state_patches() {
        let mut store = AxPreviewStore::default();
        let result = execute_preview_action_sources(
            &[r#"
action SetTheme
  input:
    theme: string

  patch theme = input.theme
  return ok
"#],
            "SetTheme",
            &BTreeMap::from([("theme".to_string(), "gold".to_string())]),
            &mut store,
        )
        .expect("action should execute");

        assert_eq!(result.redirect_to, None);
        assert_eq!(result.patches.len(), 1);
        assert_eq!(result.patches[0].op, "set");
        assert_eq!(result.patches[0].signal, "root:theme:1");
        assert_eq!(result.patches[0].value, AxValue::String("gold".to_string()));
        assert_eq!(result.patches[0].source.as_deref(), Some("action"));
    }

    #[test]
    fn preview_action_collects_query_invalidations() {
        let mut store = AxPreviewStore::default();
        let result = execute_preview_action_sources(
            &[r#"
action CreatePost
  invalidate posts
  return ok
"#],
            "CreatePost",
            &BTreeMap::new(),
            &mut store,
        )
        .expect("action should execute");

        assert_eq!(result.redirect_to, None);
        assert!(result.patches.is_empty());
        assert_eq!(
            result.invalidations,
            vec![AxPreviewInvalidation {
                target: "posts".to_string(),
                query_key: vec!["posts".to_string()],
            }]
        );
    }

    #[test]
    fn preview_action_can_use_pure_domain_helpers() {
        let mut store = AxPreviewStore::default();
        let result = execute_preview_action_sources(
            &[r#"
fn normalizeTitle(title: String) -> String
  return title

fn isSupportedStatus(status: String) -> bool
  data statuses = ["draft", "published"]
  return contains(statuses, status)

action createPost(title: string, status: string) -> Post {
  data normalizedTitle = normalizeTitle(input.title)
  require isSupportedStatus(input.status) else error "Status is not supported."

  insert posts
    title: normalizedTitle
    status: input.status

  revalidate "/posts"
  return ok
}
"#],
            "createPost",
            &BTreeMap::from([
                ("title".to_string(), "Domain Action".to_string()),
                ("status".to_string(), "published".to_string()),
            ]),
            &mut store,
        )
        .expect("action should execute with domain helpers");

        assert!(result.error.is_none());
        assert_eq!(result.redirect_to.as_deref(), Some("/posts"));
        let posts = store.collection_items("posts");
        assert!(posts.iter().any(|post| {
            preview_record_field(post, "title")
                == Some(&AxValue::String("Domain Action".to_string()))
        }));
    }

    #[test]
    fn preview_action_guard_can_use_pure_domain_helper() {
        let mut store = AxPreviewStore::default();
        let result = execute_preview_action_sources(
            &[r#"
fn isSupportedTheme(theme: String) -> bool
  data themes = ["silver", "bronze", "gold"]
  return contains(themes, theme)

action SetTheme(theme: string) {
  guard(isSupportedTheme(input.theme), "Theme is not supported.")
  patch theme = input.theme
  return ok
}
"#],
            "SetTheme",
            &BTreeMap::from([("theme".to_string(), "gold".to_string())]),
            &mut store,
        )
        .expect("guard action should execute");

        assert!(result.error.is_none());
        assert_eq!(result.patches.len(), 1);
        assert_eq!(result.patches[0].value, AxValue::String("gold".to_string()));
    }

    #[test]
    fn preview_action_query_data_can_use_domain_helpers() {
        let mut store = AxPreviewStore::default();
        let result = execute_preview_action_sources(
            &[r#"
fn normalizeStatus(status: String) -> String
  return status

action LoadMatchingPosts(status: string) {
  data posts = db.posts.all()
    where status = normalizeStatus(input.status)

  return posts
}
"#],
            "LoadMatchingPosts",
            &BTreeMap::from([("status".to_string(), "published".to_string())]),
            &mut store,
        )
        .expect("query-backed action data should execute with domain helpers");

        let AxValue::List(posts) = result.value else {
            panic!("expected action to return posts");
        };
        assert_eq!(posts.len(), 2);
    }

    #[test]
    fn preview_action_auto_invalidates_mutated_collection() {
        let mut store = AxPreviewStore::default();
        let result = execute_preview_action_sources(
            &[r#"
action CreatePost
  input:
    title: string

  insert posts
    title: input.title

  return ok
"#],
            "CreatePost",
            &BTreeMap::from([("title".to_string(), "Hello".to_string())]),
            &mut store,
        )
        .expect("action should execute");

        assert_eq!(
            result.invalidations,
            vec![AxPreviewInvalidation {
                target: "posts".to_string(),
                query_key: vec!["posts".to_string()],
            }]
        );
    }

    #[test]
    fn preview_action_dedupes_manual_and_auto_invalidations() {
        let mut store = AxPreviewStore::default();
        let result = execute_preview_action_sources(
            &[r#"
action CreatePost
  insert posts
    title: "Hello"

  invalidate posts
  return ok
"#],
            "CreatePost",
            &BTreeMap::new(),
            &mut store,
        )
        .expect("action should execute");

        assert_eq!(result.invalidations.len(), 1);
        assert_eq!(result.invalidations[0].query_key, vec!["posts".to_string()]);
    }

    #[test]
    fn preview_action_bare_invalidate_ignores_shadowing_bindings() {
        let mut store = AxPreviewStore::default();
        let result = execute_preview_action_sources(
            &[r#"
action CreatePost
  data posts = db.posts.all()
  invalidate posts
  return ok
"#],
            "CreatePost",
            &BTreeMap::new(),
            &mut store,
        )
        .expect("action should execute");

        assert_eq!(
            result.invalidations,
            vec![AxPreviewInvalidation {
                target: "posts".to_string(),
                query_key: vec!["posts".to_string()],
            }]
        );
    }

    #[test]
    fn preview_action_explicit_route_revalidation_wins_over_auto_invalidation() {
        let mut store = AxPreviewStore::default();
        let result = execute_preview_action_sources(
            &[r#"
action SavePost
  insert posts
    title: "Hello"

  revalidate "/posts"
  return ok
"#],
            "SavePost",
            &BTreeMap::new(),
            &mut store,
        )
        .expect("action should execute");

        assert_eq!(result.redirect_to.as_deref(), Some("/posts"));
        assert_eq!(
            result.invalidations,
            vec![AxPreviewInvalidation {
                target: "/posts".to_string(),
                query_key: vec!["posts".to_string()],
            }]
        );
    }

    #[test]
    fn preview_action_revalidate_route_keeps_redirect_and_invalidation() {
        let mut store = AxPreviewStore::default();
        let result = execute_preview_action_sources(
            &[r#"
action SavePost
  revalidate "/posts"
  return ok
"#],
            "SavePost",
            &BTreeMap::new(),
            &mut store,
        )
        .expect("action should execute");

        assert_eq!(result.redirect_to.as_deref(), Some("/posts"));
        assert_eq!(
            result.invalidations,
            vec![AxPreviewInvalidation {
                target: "/posts".to_string(),
                query_key: vec!["posts".to_string()],
            }]
        );
    }

    #[test]
    fn preview_action_revalidate_evaluates_bound_targets() {
        let mut store = AxPreviewStore::default();
        let result = execute_preview_action_sources(
            &[r#"
action SavePost
  data target = "/posts"
  revalidate target
  return ok
"#],
            "SavePost",
            &BTreeMap::new(),
            &mut store,
        )
        .expect("action should execute");

        assert_eq!(result.redirect_to.as_deref(), Some("/posts"));
        assert_eq!(
            result.invalidations,
            vec![AxPreviewInvalidation {
                target: "/posts".to_string(),
                query_key: vec!["posts".to_string()],
            }]
        );
    }

    #[test]
    fn preview_action_require_in_list_can_return_validation_error() {
        let mut store = AxPreviewStore::default();
        let result = execute_preview_action_sources(
            &[r#"
action SetTheme
  input:
    theme: string

  require input.theme in ["silver", "bronze", "gold"] else error "Theme is not supported."
  patch theme = input.theme
  return ok
"#],
            "SetTheme",
            &BTreeMap::from([("theme".to_string(), "blue".to_string())]),
            &mut store,
        )
        .expect("action should execute");

        let error = result.error.expect("invalid theme should return error");
        assert_eq!(error.status, 422);
        assert_eq!(error.message, "Theme is not supported.");
        assert!(result.patches.is_empty());
    }

    #[test]
    fn preview_settings_action_validates_lowered_guards() {
        let source = r#"
action ValidateSettings(workspace: String, slug: String, email: String, theme: String) {
  require input.workspace != "" else invalid({workspace: "Required"})
  require input.slug != "admin" else invalid({slug: "Reserved"})
  require Validate.email(input.email) else invalid({email: "Invalid email"})
  require input.theme in ["silver", "bronze", "gold"] else invalid({theme: "Unsupported"})
  return ok()
}
"#;
        let valid = BTreeMap::from([
            ("workspace".to_string(), "Public sample".to_string()),
            ("slug".to_string(), "sample".to_string()),
            ("email".to_string(), "builder@example.com".to_string()),
            ("theme".to_string(), "gold".to_string()),
        ]);
        let result = execute_preview_action_sources(
            &[source],
            "ValidateSettings",
            &valid,
            &mut AxPreviewStore::default(),
        )
        .expect("valid preview action");
        assert!(result.error.is_none());
        for (field, value, message) in [
            ("workspace", "", "Required"),
            ("slug", "admin", "Reserved"),
            ("email", "invalid", "Invalid email"),
            ("theme", "blue", "Unsupported"),
        ] {
            let mut input = valid.clone();
            input.insert(field.to_string(), value.to_string());
            let result = execute_preview_action_sources(
                &[source],
                "ValidateSettings",
                &input,
                &mut AxPreviewStore::default(),
            )
            .expect("validation should not cause a runtime error");
            let error = result.error.expect("invalid input must be rejected");
            assert_eq!(error.status, 422);
            let AxValue::Record(payload) = error.value else {
                panic!("validation payload must be a record");
            };
            let Some(AxValue::Record(fields)) = payload.get("fields") else {
                panic!("validation payload must contain field errors");
            };
            assert_eq!(fields.get(field), Some(&AxValue::from(message)));
        }
    }

    #[test]
    fn preview_lowered_comparisons_preserve_grouping_and_short_circuit() {
        let scope = BTreeMap::from([(
            "input".to_string(),
            AxValue::record([("slug", AxValue::from("a\"b"))]),
        )]);
        for (expr, expected) in [
            (r#"(input.slug == "a\"b".to_string())"#, true),
            (
                r#"((input.slug != "".to_string()) && Validate::email("bad".to_string()))"#,
                false,
            ),
            ("(false && unknown())", false),
            ("(true || unknown())", true),
            (
                r#"(true && contains(vec!["gold".to_string()], "gold".to_string()))"#,
                true,
            ),
            ("(!(2 >= 3))", true),
            ("(9007199254740993 > 9007199254740992)", true),
        ] {
            assert_eq!(
                eval_preview_expr(&AxRustExpr::new(expr), &scope, &backend::AxEnv::default())
                    .expect(expr),
                AxValue::Bool(expected)
            );
        }
    }

    #[test]
    fn preview_action_require_in_variable_list_allows_valid_value() {
        let mut store = AxPreviewStore::default();
        let result = execute_preview_action_sources(
            &[r#"
action SetTheme
  input:
    theme: string

  data themes = ["silver", "bronze", "gold"]
  require input.theme in themes else error "Theme is not supported."
  patch theme = input.theme
  return ok
"#],
            "SetTheme",
            &BTreeMap::from([("theme".to_string(), "gold".to_string())]),
            &mut store,
        )
        .expect("action should execute");

        assert!(result.error.is_none());
        assert_eq!(result.patches.len(), 1);
        assert_eq!(result.patches[0].value, AxValue::String("gold".to_string()));
    }

    #[test]
    fn preview_action_can_use_backend_root_data() {
        let mut store = AxPreviewStore::default();
        let backend = r#"
backend
  data themes: List<String> = ["silver", "bronze", "gold"]
"#;
        let action = r#"
action SetTheme
  input:
    theme: string

  require input.theme in themes else error "Theme is not supported."
  patch theme = input.theme
  return ok
"#;

        let result = execute_preview_action_sources(
            &[backend, action],
            "SetTheme",
            &BTreeMap::from([("theme".to_string(), "gold".to_string())]),
            &mut store,
        )
        .expect("action should execute");

        assert!(result.error.is_none());
        assert_eq!(result.patches[0].value, AxValue::String("gold".to_string()));
    }

    #[test]
    fn preview_action_coerces_multiple_typed_inputs() {
        let mut store = AxPreviewStore::default();
        let result = execute_preview_action_sources(
            &[r#"
action UpdatePreferences
  input:
    displayName: string
    count: i64
    newsletter: bool

  return input
"#],
            "UpdatePreferences",
            &BTreeMap::from([
                ("displayName".to_string(), "Vladan".to_string()),
                ("count".to_string(), "42".to_string()),
                ("newsletter".to_string(), "on".to_string()),
            ]),
            &mut store,
        )
        .expect("action should execute");

        let AxValue::Record(fields) = result.value else {
            panic!("expected input record");
        };
        assert_eq!(
            fields.get("displayName"),
            Some(&AxValue::String("Vladan".to_string()))
        );
        assert_eq!(fields.get("count"), Some(&AxValue::Number(42)));
        assert_eq!(fields.get("newsletter"), Some(&AxValue::Bool(true)));
    }

    #[test]
    fn preview_action_json_inputs_decode_without_exposing_rejected_values() {
        let source = "action Save(count: Int) {\n  return input.count\n}";
        let mut store = AxPreviewStore::default();
        for body in [
            r#"{}"#,
            r#"{"count":"PRIVATE_VALUE"}"#,
            r#"{"count":[]}"#,
            "broken-json",
        ] {
            let request = server::AxHttpRequest::new("POST", "/save")
                .with_header("Content-Type", "application/json")
                .with_body(body.as_bytes().to_vec());
            let error = execute_preview_action_request_sources_with_storage(
                &[source],
                "Save",
                &request,
                &server::AxUnavailableFileStorage,
                &mut store,
            )
            .unwrap_err();
            assert!(matches!(error, PreviewError::InvalidInput { ref field } if field == "count"));
            assert!(!error.to_string().contains("PRIVATE_VALUE"));
        }
        let request = server::AxHttpRequest::new("POST", "/save")
            .with_header("Content-Type", "application/json")
            .with_body(br#"{"count":42}"#.to_vec());
        let result = execute_preview_action_request_sources_with_storage(
            &[source],
            "Save",
            &request,
            &server::AxUnavailableFileStorage,
            &mut store,
        )
        .unwrap();
        assert_eq!(result.value, AxValue::Number(42));
    }

    #[test]
    fn preview_record_inputs_validate_before_action_steps() {
        let source = r#"
export type Author {
  name: String
}
export type PostInput {
  title: String
  summary?: String
  tags: String[]
  author: Author
  count: Int
  score: Float
}
action Save(post: PostInput) {
  return input.post
}
"#;
        let route_source = format!("{source}\nroute POST \"/save\" {{\n  input:\n    post: PostInput\n  return json(input.post)\n}}");
        let mut store = AxPreviewStore::default();
        let valid = serde_json::json!({"title":"Hello", "tags":["rust"], "author":{"name":"Ada", "extra":true}, "count":3, "score":1.25, "extra":true});
        let request = server::AxHttpRequest::new("POST", "/save")
            .with_header("Content-Type", "application/json")
            .with_body(serde_json::to_vec(&serde_json::json!({"post":valid})).unwrap());
        let result = execute_preview_action_request_sources_with_storage(
            &[source],
            "Save",
            &request,
            &server::AxUnavailableFileStorage,
            &mut store,
        )
        .unwrap();
        assert_eq!(
            preview_value_to_json(&result.value),
            serde_json::json!({"title":"Hello", "summary":null, "tags":["rust"], "author":{"name":"Ada"}, "count":3, "score":1.25})
        );
        let response =
            execute_preview_route_request_sources(&[&route_source], &request, &mut store)
                .unwrap()
                .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&response.body).unwrap(),
            preview_value_to_json(&result.value)
        );
        for value in [
            serde_json::Value::Null,
            serde_json::Value::String(valid.to_string()),
            serde_json::json!({"title":"PRIVATE_VALUE"}),
            {
                let mut value = valid.clone();
                value["title"] = serde_json::json!(123);
                value
            },
            {
                let mut value = valid.clone();
                value["tags"] = serde_json::json!([1]);
                value
            },
            {
                let mut value = valid.clone();
                value["author"] = serde_json::json!({"name":false});
                value
            },
            {
                let mut value = valid.clone();
                value["count"] = serde_json::json!(18446744073709551615_u64);
                value
            },
        ] {
            let request = server::AxHttpRequest::new("POST", "/save")
                .with_header("Content-Type", "application/json")
                .with_body(serde_json::to_vec(&serde_json::json!({"post":value})).unwrap());
            let error = execute_preview_action_request_sources_with_storage(
                &[source],
                "Save",
                &request,
                &server::AxUnavailableFileStorage,
                &mut store,
            )
            .unwrap_err();
            assert!(matches!(error, PreviewError::InvalidInput { ref field } if field == "post"));
            assert!(!error.to_string().contains("PRIVATE_VALUE"));
            let error =
                execute_preview_route_request_sources(&[&route_source], &request, &mut store)
                    .unwrap_err();
            assert!(matches!(error, PreviewError::InvalidInput { ref field } if field == "post"));
        }
    }

    #[test]
    fn preview_action_rejects_invalid_integer_input() {
        let mut store = AxPreviewStore::default();
        let error = execute_preview_action_sources(
            &[r#"
action UpdateCount
  input:
    count: i64

  return input
"#],
            "UpdateCount",
            &BTreeMap::from([("count".to_string(), "many".to_string())]),
            &mut store,
        )
        .expect_err("invalid integer should fail");

        assert!(matches!(error, PreviewError::InvalidInput { ref field } if field == "count"));
    }

    #[test]
    fn preview_action_allows_missing_optional_input() {
        let mut store = AxPreviewStore::default();
        let result = execute_preview_action_sources(
            &[r#"
action CreatePost
  input:
    title: string
    summary?: string

  return input
"#],
            "CreatePost",
            &BTreeMap::from([("title".to_string(), "Hello".to_string())]),
            &mut store,
        )
        .expect("optional input can be missing");

        let AxValue::Record(fields) = result.value else {
            panic!("expected input record");
        };
        assert_eq!(
            fields.get("title"),
            Some(&AxValue::String("Hello".to_string()))
        );
        assert_eq!(fields.get("summary"), Some(&AxValue::Null));
    }

    #[test]
    fn preview_action_rejects_missing_required_input() {
        let mut store = AxPreviewStore::default();
        let error = execute_preview_action_sources(
            &[r#"
action CreatePost
  input:
    title: string

  return input
"#],
            "CreatePost",
            &BTreeMap::new(),
            &mut store,
        )
        .expect_err("missing required input should fail");

        assert!(matches!(error, PreviewError::InvalidInput { ref field } if field == "title"));
    }

    #[test]
    fn preview_action_uses_default_input_values() {
        let mut store = AxPreviewStore::default();
        let result = execute_preview_action_sources(
            &[r#"
action SetLanguage
  input:
    language?: string = "sr"
    count: i64 = 0
    newsletter: bool = true

  return input
"#],
            "SetLanguage",
            &BTreeMap::new(),
            &mut store,
        )
        .expect("default inputs should execute");

        let AxValue::Record(fields) = result.value else {
            panic!("expected input record");
        };
        assert_eq!(
            fields.get("language"),
            Some(&AxValue::String("sr".to_string()))
        );
        assert_eq!(fields.get("count"), Some(&AxValue::Number(0)));
        assert_eq!(fields.get("newsletter"), Some(&AxValue::Bool(true)));
    }

    #[test]
    fn preview_action_rejects_default_input_type_mismatch() {
        let mut store = AxPreviewStore::default();
        let error = execute_preview_action_sources(
            &[r#"
action SetCount
  input:
    count: i64 = "many"

  return input
"#],
            "SetCount",
            &BTreeMap::new(),
            &mut store,
        )
        .expect_err("mismatched default should fail");

        assert!(error
            .to_string()
            .contains("default value for input `count` does not match expected i64"));
    }

    #[test]
    fn preview_route_sources_return_json_payload() {
        let mut store = AxPreviewStore::default();
        let response = execute_preview_route_sources(
            &[r#"
route GET "/api/posts"
  data posts = db.posts.all()
    where status = "published"
    order created_at desc
    limit 2
  return posts
"#],
            "GET",
            "/api/posts",
            &mut store,
        )
        .expect("route should execute")
        .expect("route should match");

        assert_eq!(response.status, 200);
        assert_eq!(response.content_type, "application/json; charset=utf-8");

        let body = String::from_utf8(response.body).expect("json response should be utf-8");
        assert!(body.contains("Hello Axonyx"));
        assert!(body.contains("Docs Without Bloat"));
        assert!(!body.contains("Draft Preview"));
    }

    #[test]
    fn preview_route_sources_support_http_return_helpers() {
        let mut store = AxPreviewStore::default();
        let response = execute_preview_route_sources(
            &[r#"
route GET "/api/posts"
  data posts = db.posts.all()
  return json(posts)
"#],
            "GET",
            "/api/posts",
            &mut store,
        )
        .expect("json route should execute")
        .expect("json route should match");

        assert_eq!(response.status, 200);
        assert_eq!(response.content_type, "application/json; charset=utf-8");

        let response = execute_preview_route_sources(
            &[r#"
route GET "/go"
  return redirect("/next")
"#],
            "GET",
            "/go",
            &mut store,
        )
        .expect("redirect route should execute")
        .expect("redirect route should match");

        assert_eq!(response.status, 303);
        assert_eq!(
            response.headers.get("Location").map(String::as_str),
            Some("/next")
        );

        let response = execute_preview_route_sources(
            &[r#"
route DELETE "/api/posts"
  return noContent()
"#],
            "DELETE",
            "/api/posts",
            &mut store,
        )
        .expect("no content route should execute")
        .expect("no content route should match");

        assert_eq!(response.status, 204);
        assert!(response.body.is_empty());
    }

    #[test]
    fn preview_route_sources_apply_headers_and_cookies() {
        let mut store = AxPreviewStore::default();
        let response = execute_preview_route_sources(
            &[r#"
route GET "/api/session"
  header "Cache-Control" = "no-store"
  cookie "theme" = query.theme
  clearCookie "flash"
  return json("ok")
"#],
            "GET",
            "/api/session?theme=gold",
            &mut store,
        )
        .expect("route should execute")
        .expect("route should match");

        assert_eq!(
            response.headers.get("Cache-Control").map(String::as_str),
            Some("no-store")
        );
        assert!(response
            .set_cookies
            .iter()
            .any(|cookie| cookie == "theme=gold; Path=/"));
        assert!(response
            .set_cookies
            .iter()
            .any(|cookie| cookie == "flash=; Path=/; Max-Age=0"));
    }

    #[test]
    fn preview_route_sources_apply_production_hooks() {
        let mut store = AxPreviewStore::default();
        let response = execute_preview_route_sources(
            &[r#"
route GET "/api/admin"
  before Security.headers
  after Cache.noStore
  before Auth.session
  return json("ok")
"#],
            "GET",
            "/api/admin",
            &mut store,
        )
        .expect("route should execute")
        .expect("route should match");

        assert_eq!(response.status, 401);
        assert_eq!(
            response
                .headers
                .get("X-Content-Type-Options")
                .map(String::as_str),
            Some("nosniff")
        );
        assert_eq!(
            response.headers.get("Cache-Control").map(String::as_str),
            Some("no-store")
        );

        let request =
            server::AxHttpRequest::new("GET", "/api/admin").with_header("Cookie", "session=abc123");
        let response = execute_preview_route_request_sources(
            &[r#"
route GET "/api/admin"
  before Auth.session
  return json(Auth.session)
"#],
            &request,
            &mut store,
        )
        .expect("route should execute")
        .expect("route should match");

        assert_eq!(response.status, 200);
    }

    #[test]
    fn preview_route_sources_can_read_request_context() {
        let mut store = AxPreviewStore::default();
        let request = server::AxHttpRequest::new("POST", "/api/session?source=form")
            .with_header("Cookie", "theme=gold; session=abc123")
            .with_header("User-Agent", "AxonyxTest")
            .with_body(b"name=Axonyx".to_vec());
        let response = execute_preview_route_request_sources(
            &[r#"
route POST "/api/session"
  data theme = request.cookies.theme
  data session = request.cookies.session
  data agent = request.headers.user_agent
  data body = request.body
  return json(theme)
"#],
            &request,
            &mut store,
        )
        .expect("route should execute")
        .expect("route should match");

        let body = String::from_utf8(response.body).expect("json response should be utf-8");
        assert_eq!(body, "\"gold\"");
    }

    #[test]
    fn preview_route_sources_can_require_request_values() {
        let mut store = AxPreviewStore::default();
        let source = r#"
route GET "/api/admin"
  require request.cookies.session
  return json("ok")
"#;
        let request = server::AxHttpRequest::new("GET", "/api/admin");
        let response = execute_preview_route_request_sources(&[source], &request, &mut store)
            .expect("route should execute")
            .expect("route should match");

        assert_eq!(response.status, 401);
        let body = String::from_utf8(response.body).expect("json response should be utf-8");
        assert!(body.contains("unauthorized"));

        let request =
            server::AxHttpRequest::new("GET", "/api/admin").with_header("Cookie", "session=abc123");
        let response = execute_preview_route_request_sources(&[source], &request, &mut store)
            .expect("route should execute")
            .expect("route should match");

        assert_eq!(response.status, 200);
        let body = String::from_utf8(response.body).expect("json response should be utf-8");
        assert_eq!(body, "\"ok\"");
    }

    #[test]
    fn preview_route_sources_can_use_require_fallbacks() {
        let mut store = AxPreviewStore::default();
        let response = execute_preview_route_request_sources(
            &[r#"
route GET "/api/admin"
  require request.cookies.session else redirect("/login")
  return json("ok")
"#],
            &server::AxHttpRequest::new("GET", "/api/admin"),
            &mut store,
        )
        .expect("route should execute")
        .expect("route should match");

        assert_eq!(response.status, 303);
        assert_eq!(
            response.headers.get("Location").map(String::as_str),
            Some("/login")
        );
    }

    #[test]
    fn preview_invalid_guard_returns_422_with_field_messages() {
        let mut store = AxPreviewStore::default();
        let response = execute_preview_route_request_sources(
            &[r#"
route GET "/api/register" {
  require Validate.email("invalid") else invalid({email: "Email is required."})
  return json("ok")
}
"#],
            &server::AxHttpRequest::new("GET", "/api/register"),
            &mut store,
        )
        .expect("route should execute")
        .expect("route should match");
        assert_eq!(response.status, 422);
        let body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
        assert_eq!(body["error"], "invalid_input");
        assert_eq!(body["fields"]["email"], "Email is required.");
        assert!(response.set_cookies.is_empty());
    }

    #[test]
    fn preview_optional_password_verification_handles_missing_and_corrupt_credentials() {
        let hash = password::AxPassword::hash("correct").unwrap();
        let value = AxValuePlan::Call {
            path: vec!["Password".into(), "verifyOptional".into()],
            args: vec![
                AxRustExpr::new("\"correct\""),
                AxRustExpr::new("credential?.password_hash"),
            ],
        };
        for (credential, expected) in [
            (AxValue::Null, Some(false)),
            (
                AxValue::Record(BTreeMap::from([(
                    "password_hash".into(),
                    AxValue::String(hash),
                )])),
                Some(true),
            ),
            (
                AxValue::Record(BTreeMap::from([(
                    "password_hash".into(),
                    AxValue::String("secret-invalid-hash".into()),
                )])),
                None,
            ),
        ] {
            let result = eval_preview_value_with_functions(
                &value,
                &BTreeMap::from([("credential".into(), credential)]),
                &backend::AxEnv::default(),
                None,
                &AxPreviewStore::default(),
                &BTreeMap::new(),
            );
            match expected {
                Some(expected) => assert_eq!(result.unwrap(), AxValue::Bool(expected)),
                None => {
                    let error = result.unwrap_err().to_string();
                    assert!(error.contains("password verification failed"));
                    assert!(!error.contains("secret-invalid-hash"));
                }
            }
        }
    }

    #[test]
    fn preview_password_verify_matches_runtime_without_exposing_hash_errors() {
        let hash = password::AxPassword::hash("correct").unwrap();
        let source = format!(
            r#"
route POST "/login"
  data storedHash = "{hash}"
  data verified = Password.verify(request.form.password, storedHash)
  require verified
  return json("ok")
"#
        );
        for (value, status) in [("correct", 200), ("wrong", 401)] {
            let request = server::AxHttpRequest::new("POST", "/login")
                .with_body(format!("password={value}").into_bytes());
            let response = execute_preview_route_request_sources(
                &[&source],
                &request,
                &mut AxPreviewStore::default(),
            )
            .unwrap()
            .unwrap();
            assert_eq!(response.status, status);
        }
        let bad_source = source.replace(&hash, "invalid-secret-hash");
        let error = execute_preview_route_request_sources(
            &[&bad_source],
            &server::AxHttpRequest::new("POST", "/login").with_body(b"password=correct".to_vec()),
            &mut AxPreviewStore::default(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("password verification failed"));
        assert!(!error.to_string().contains("invalid-secret-hash"));
    }

    #[test]
    fn preview_uuid_new_generates_distinct_v4_identifiers() {
        let source = "route POST \"/id\"\n  data id = Uuid.new()\n  return json(id)\n";
        let request = server::AxHttpRequest::new("POST", "/id");
        let mut values = Vec::new();
        for _ in 0..2 {
            let response = execute_preview_route_request_sources(
                &[source],
                &request,
                &mut AxPreviewStore::default(),
            )
            .unwrap()
            .unwrap();
            let value: String = serde_json::from_slice(&response.body).unwrap();
            assert_eq!(uuid::Uuid::parse_str(&value).unwrap().get_version_num(), 4);
            values.push(value);
        }
        assert_ne!(values[0], values[1]);
    }

    #[test]
    fn preview_evaluates_lowered_addition_with_compiled_scalar_semantics() {
        for (expression, expected) in [
            (r#""Count: " + 42"#, AxValue::from("Count: 42")),
            (r#"42 + " items""#, AxValue::from("42 items")),
            (r#""ratio=" + 2.5"#, AxValue::from("ratio=2.5")),
            (r#""enabled=" + true"#, AxValue::from("enabled=true")),
            ("2 + 0.5", AxValue::from(2.5)),
            (r#""1" + 2 + 3"#, AxValue::from("123")),
        ] {
            let source = format!("route GET \"/sum\" {{\n  return json({expression})\n}}");
            let response = execute_preview_route_request_sources(
                &[&source],
                &server::AxHttpRequest::new("GET", "/sum"),
                &mut AxPreviewStore::default(),
            )
            .unwrap()
            .unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&response.body).unwrap(),
                preview_value_to_json(&expected)
            );
        }
    }

    #[test]
    fn preview_password_hash_round_trip_and_secret_free_errors() {
        let source = r#"
route POST "/register"
  data hash = Password.hash(request.form.password)
  data verified = Password.verify(request.form.password, hash)
  require verified
  return json("ok")
"#;
        let request = server::AxHttpRequest::new("POST", "/register")
            .with_body(b"password=correct-secret".to_vec());
        let response = execute_preview_route_request_sources(
            &[source],
            &request,
            &mut AxPreviewStore::default(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(response.status, 200);
        let error = execute_preview_route_request_sources(
            &[&source.replace("request.form.password)", "42)")],
            &request,
            &mut AxPreviewStore::default(),
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("Password.hash requires String argument"));
        assert!(!error.to_string().contains("correct-secret"));
        let empty =
            server::AxHttpRequest::new("POST", "/register").with_body(b"password=".to_vec());
        let error = execute_preview_route_request_sources(
            &[source],
            &empty,
            &mut AxPreviewStore::default(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("password hashing failed"));
    }

    #[test]
    fn preview_login_throttle_returns_429_and_preserves_independent_keys() {
        let source = r#"
route POST "/login" {
  before Login.throttle(request.form.email, 1, 60)
  return json("ok")
}
"#;
        let mut store = AxPreviewStore::default();
        let request = server::AxHttpRequest::new("POST", "/login").with_body(b"email=one".to_vec());
        let first = execute_preview_route_request_sources(&[source], &request, &mut store)
            .unwrap()
            .unwrap();
        assert_eq!(first.status, 200);
        let blocked = execute_preview_route_request_sources(&[source], &request, &mut store)
            .unwrap()
            .unwrap();
        assert_eq!(blocked.status, 429);
        let retry = blocked
            .headers
            .get("Retry-After")
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert!((1..=60).contains(&retry));
        assert_eq!(
            blocked.headers.get("Cache-Control").map(String::as_str),
            Some("no-store")
        );
        let other = server::AxHttpRequest::new("POST", "/login").with_body(b"email=two".to_vec());
        assert_eq!(
            execute_preview_route_request_sources(&[source], &other, &mut store)
                .unwrap()
                .unwrap()
                .status,
            200
        );
    }

    #[test]
    fn preview_action_throttle_runs_before_work_and_isolates_actions_and_keys() {
        let source = r#"
action SignIn(email: String) {
  before Login.throttle(input.email, 1, 60)
  require false else invalid({email: "Invalid credentials."})
  return ok
}
action Install(email: String) {
  before Login.throttle(input.email, 1, 60)
  return ok
}
"#;
        let mut store = AxPreviewStore::default();
        let input = BTreeMap::from([("email".to_string(), "one".to_string())]);
        let first =
            execute_preview_action_sources(&[source], "SignIn", &input, &mut store).unwrap();
        assert_eq!(first.error.unwrap().status, 422);
        let blocked =
            execute_preview_action_sources(&[source], "SignIn", &input, &mut store).unwrap();
        let error = blocked.error.unwrap();
        assert_eq!(error.status, 429);
        assert!(matches!(error.value, AxValue::Record(ref fields)
            if matches!(fields.get("retryAfter"), Some(AxValue::Number(1..=60)))));
        assert!(blocked.patches.is_empty());
        assert!(blocked.cookies.is_empty());
        assert!(blocked.invalidations.is_empty());
        assert!(
            execute_preview_action_sources(&[source], "Install", &input, &mut store)
                .unwrap()
                .error
                .is_none()
        );
        let other = BTreeMap::from([("email".to_string(), "two".to_string())]);
        assert_eq!(
            execute_preview_action_sources(&[source], "SignIn", &other, &mut store)
                .unwrap()
                .error
                .unwrap()
                .status,
            422
        );
    }

    #[test]
    fn preview_account_throttle_shares_case_variants_but_not_other_accounts() {
        let source = r#"
action SignIn(email: String) {
  before Login.throttle(Login.accountKey(input.email), 2, 60)
  before Login.throttle("login:global", 3, 60)
  return ok
}
"#;
        let mut store = AxPreviewStore::default();
        for email in ["Owner@Example.test", "owner@example.TEST"] {
            let input = BTreeMap::from([("email".to_string(), email.to_string())]);
            assert!(
                execute_preview_action_sources(&[source], "SignIn", &input, &mut store)
                    .unwrap()
                    .error
                    .is_none()
            );
        }
        let owner = BTreeMap::from([("email".to_string(), "owner@example.test".to_string())]);
        assert_eq!(
            execute_preview_action_sources(&[source], "SignIn", &owner, &mut store)
                .unwrap()
                .error
                .unwrap()
                .status,
            429
        );
        let other = BTreeMap::from([("email".to_string(), "other@example.test".to_string())]);
        assert!(
            execute_preview_action_sources(&[source], "SignIn", &other, &mut store)
                .unwrap()
                .error
                .is_none()
        );
        let third = BTreeMap::from([("email".to_string(), "third@example.test".to_string())]);
        assert_eq!(
            execute_preview_action_sources(&[source], "SignIn", &third, &mut store)
                .unwrap()
                .error
                .unwrap()
                .status,
            429
        );
    }

    #[test]
    fn preview_route_sources_can_use_auth_request_aliases() {
        let mut store = AxPreviewStore::default();
        let source = r#"
route GET "/api/admin"
  require Auth.bearer else redirect("/login")
  data token = Auth.bearer
  data session = Auth.session
  return json(token)
"#;
        let response = execute_preview_route_request_sources(
            &[source],
            &server::AxHttpRequest::new("GET", "/api/admin"),
            &mut store,
        )
        .expect("route should execute")
        .expect("route should match");

        assert_eq!(response.status, 303);
        assert_eq!(
            response.headers.get("Location").map(String::as_str),
            Some("/login")
        );

        let request = server::AxHttpRequest::new("GET", "/api/admin")
            .with_header("Authorization", "Bearer abc")
            .with_header("Cookie", "session=s123");
        let response = execute_preview_route_request_sources(&[source], &request, &mut store)
            .expect("route should execute")
            .expect("route should match");

        assert_eq!(response.status, 200);
        let body = String::from_utf8(response.body).expect("json response should be utf-8");
        assert_eq!(body, "\"abc\"");
    }

    #[test]
    fn preview_route_sources_can_use_signed_session_alias() {
        let secret_prev = std::env::var("AX_SECRET_SESSION_KEY").ok();
        std::env::set_var("AX_SECRET_SESSION_KEY", "local-secret");

        let mut store = AxPreviewStore::default();
        let source = r#"
route GET "/api/admin"
  require Auth.signedSession else redirect("/login")
  data session = Auth.signedSession
  return json(session)
"#;

        let response = execute_preview_route_request_sources(
            &[source],
            &server::AxHttpRequest::new("GET", "/api/admin"),
            &mut store,
        )
        .expect("route should execute")
        .expect("route should match");

        assert_eq!(response.status, 303);

        let signed = server::AxAuth::sign_session("s123", "local-secret");
        let request = server::AxHttpRequest::new("GET", "/api/admin")
            .with_header("Cookie", format!("session={signed}"));
        let response = execute_preview_route_request_sources(&[source], &request, &mut store)
            .expect("route should execute")
            .expect("route should match");

        assert_eq!(response.status, 200);
        let body = String::from_utf8(response.body).expect("json response should be utf-8");
        assert_eq!(body, "\"s123\"");

        if let Some(value) = secret_prev {
            std::env::set_var("AX_SECRET_SESSION_KEY", value);
        } else {
            std::env::remove_var("AX_SECRET_SESSION_KEY");
        }
    }

    #[test]
    fn preview_route_sources_can_read_structured_request_body() {
        let mut store = AxPreviewStore::default();
        let request = server::AxHttpRequest::new("POST", "/api/form")
            .with_body(b"title=Hello+Axonyx&excerpt=Fast%20forms".to_vec());
        let response = execute_preview_route_request_sources(
            &[r#"
route POST "/api/form"
  data title = request.form.title
  return json(title)
"#],
            &request,
            &mut store,
        )
        .expect("form route should execute")
        .expect("form route should match");

        let body = String::from_utf8(response.body).expect("json response should be utf-8");
        assert_eq!(body, "\"Hello Axonyx\"");

        let request = server::AxHttpRequest::new("POST", "/api/json")
            .with_body(br#"{"title":"Hello JSON","count":3}"#.to_vec());
        let response = execute_preview_route_request_sources(
            &[r#"
route POST "/api/json"
  data title = request.json.title
  data count = request.json.count
  return json(count)
"#],
            &request,
            &mut store,
        )
        .expect("json route should execute")
        .expect("json route should match");

        let body = String::from_utf8(response.body).expect("json response should be utf-8");
        assert_eq!(body, "3");
    }

    #[test]
    fn preview_route_sources_can_use_typed_request_input() {
        let mut store = AxPreviewStore::default();
        let source = r#"
route POST "/api/posts"
  input:
    title: string
    count: i64
    featured?: bool = false

  return json(input.count)
"#;

        let request = server::AxHttpRequest::new("POST", "/api/posts")
            .with_body(br#"{"title":"Hello","count":3}"#.to_vec());
        let response = execute_preview_route_request_sources(&[source], &request, &mut store)
            .expect("json route should execute")
            .expect("route should match");

        let body = String::from_utf8(response.body).expect("json response should be utf-8");
        assert_eq!(body, "3");

        let request =
            server::AxHttpRequest::new("POST", "/api/posts").with_body(b"title=Hello".to_vec());
        let error = execute_preview_route_request_sources(&[source], &request, &mut store)
            .expect_err("missing typed input should fail");

        assert!(matches!(error, PreviewError::InvalidInput { ref field } if field == "count"));
    }

    #[test]
    fn preview_route_sources_can_use_params_and_query() {
        let mut store = AxPreviewStore::default();
        let response = execute_preview_route_sources(
            &[r#"
route GET "/api/posts/:slug"
  data posts = db.posts.all()
    where slug = params.slug
    where status = query.status
  return posts
"#],
            "GET",
            "/api/posts/draft-preview?status=draft",
            &mut store,
        )
        .expect("route should execute")
        .expect("route should match");

        let body = String::from_utf8(response.body).expect("json response should be utf-8");
        assert!(body.contains("Draft Preview"));
        assert!(!body.contains("Hello Axonyx"));
    }

    #[test]
    fn preview_route_sources_can_return_not_found_fallback() {
        let mut store = AxPreviewStore::default();
        let response = execute_preview_route_sources(
            &[r#"
route GET "/api/posts/:slug"
  data post = db.posts.first()
    .where({ slug: params.slug })
  require post else notFound()
  return json(post)
"#],
            "GET",
            "/api/posts/missing-post",
            &mut store,
        )
        .expect("route should execute")
        .expect("route should match");

        assert_eq!(response.status, 404);
        assert_eq!(String::from_utf8(response.body).unwrap(), "not found");
    }

    #[test]
    fn preview_route_sources_can_return_forbidden_fallback() {
        let mut store = AxPreviewStore::default();
        let response = execute_preview_route_sources(
            &[r#"
route GET "/api/admin"
  require false else forbidden()
  return json("ok")
"#],
            "GET",
            "/api/admin",
            &mut store,
        )
        .expect("route should execute")
        .expect("route should match");

        assert_eq!(response.status, 403);
        assert_eq!(response.content_type, "application/json; charset=utf-8");
        assert_eq!(response.body, br#"{"error":"forbidden"}"#);
    }

    #[test]
    fn preview_route_sources_prefer_static_path_over_dynamic_match() {
        let mut store = AxPreviewStore::default();
        let response = execute_preview_route_sources(
            &[r#"
route GET "/api/posts/:slug"
  return "dynamic"

route GET "/api/posts/featured"
  return "featured"
"#],
            "GET",
            "/api/posts/featured",
            &mut store,
        )
        .expect("route should execute")
        .expect("route should match");

        let body = String::from_utf8(response.body).expect("json response should be utf-8");
        assert_eq!(body, "\"featured\"");
    }

    #[test]
    fn previews_page_route_with_request_context_in_page_and_loader() {
        let store = AxPreviewStore::default();
        let html = preview_ax_route_with_request_context(
            &[],
            &[r#"
loader PostDetail
  data posts = db.posts.all()
    where slug = params.slug
    where status = query.status
  return posts
"#],
            &[],
            r#"
page Post
  Copy -> params.slug
  data posts = load PostDetail
  each post in posts
    Copy -> post.title
"#,
            "/posts/draft-preview?status=draft",
            &BTreeMap::from([("slug".to_string(), "draft-preview".to_string())]),
            &store,
        )
        .expect("page should render with request context");

        assert!(html.contains("draft-preview"));
        assert!(html.contains("Draft Preview"));
        assert!(!html.contains("Hello Axonyx"));
    }

    #[test]
    fn previews_canonical_route_context_in_modern_asx() {
        let store = AxPreviewStore::default();
        let html = preview_ax_route_with_request_context(
            &[],
            &[],
            &[],
            r#"
page RouteProbe() {
  return ASX {
    <>
      <Copy>{route.path}</Copy>
      <Copy>{route.section}</Copy>
      <Copy>{route.subsection}</Copy>
      <Copy>{route.params.slug}</Copy>
      <Copy>{query.mode}</Copy>
    </>
  }
}
"#,
            "/docs/getting-started?mode=preview#intro",
            &BTreeMap::from([("slug".to_string(), "getting-started".to_string())]),
            &store,
        )
        .expect("page should render with canonical route context");

        assert!(html.contains("/docs/getting-started"));
        assert!(html.contains(">docs</p>"));
        assert!(html.contains(">getting-started</p>"));
        assert!(html.contains(">preview</p>"));
    }

    #[test]
    fn root_route_context_uses_stable_empty_segments() {
        let scope = build_preview_route_scope("/?mode=home", &BTreeMap::new(), &BTreeMap::new());
        let Some(AxValue::Record(route)) = scope.get("route") else {
            panic!("route context should be a record");
        };

        assert_eq!(route.get("path"), Some(&AxValue::String("/".to_string())));
        assert_eq!(route.get("section"), Some(&AxValue::String(String::new())));
        assert_eq!(
            route.get("subsection"),
            Some(&AxValue::String(String::new()))
        );
    }

    #[test]
    fn route_context_drives_props_on_imported_shell_components() {
        let store = AxPreviewStore::default();
        let import_resolver = |source: &str| {
            (source == "@/ActiveLink.asx").then(|| {
                r#"
component ActiveLink(active = false) {
  render ASX {
    <a data-active={active}><Slot /></a>
  }
}
"#
                .to_string()
            })
        };
        let html = preview_ax_route_with_request_context_and_imports(
            &[],
            &[],
            &[],
            r#"
import { ActiveLink } from "@/ActiveLink.asx"

page DocsShell() {
  return ASX {
    <ActiveLink active={route.section == "docs"}>{route.subsection}</ActiveLink>
  }
}
"#,
            "/docs/runtime",
            &BTreeMap::new(),
            &store,
            &import_resolver,
        )
        .expect("route context should flow through imported component props");

        assert!(html.contains("data-active=\"true\""));
        assert!(html.contains(">runtime</a>"));
    }

    #[test]
    fn previews_head_metadata_inside_html_head() {
        let html = preview_ax_page(
            r#"
page Home
  title "Axonyx Site"
  meta name: "description", content: "Fast pages with minimal JS."
  link rel: "icon", href: "/favicon.svg", type: "image/svg+xml"
  script src: "/app.js", defer: true
  Copy -> "Hello"
"#,
        )
        .expect("preview should render");

        assert!(html.contains("<title>Axonyx Site</title>"));
        assert!(
            html.contains("<meta name=\"description\" content=\"Fast pages with minimal JS.\">")
        );
        assert!(html.contains("<link rel=\"icon\" href=\"/favicon.svg\" type=\"image/svg+xml\">"));
        assert!(html.contains("<script src=\"/app.js\" defer=\"true\"></script>"));
    }

    #[test]
    fn page_title_overrides_layout_title_while_layout_meta_stays() {
        let html = preview_ax_app(
            Some(
                r#"
page RootLayout
  title "Layout Title"
  meta name: "description", content: "Layout description."
  Slot
"#,
            ),
            r#"
page Home
  title "Page Title"
  link rel: "icon", href: "/favicon.svg"
  Copy -> "Body"
"#,
        )
        .expect("layout preview should render");

        assert!(html.contains("<title>Page Title</title>"));
        assert!(html.contains("<meta name=\"description\" content=\"Layout description.\">"));
        assert!(html.contains("<link rel=\"icon\" href=\"/favicon.svg\">"));
    }

    #[test]
    fn api_response_validation_modes_have_safe_defaults() {
        assert_eq!(
            AxApiResponseValidationMode::default(),
            AxApiResponseValidationMode::Development
        );
        assert!(AxApiResponseValidationMode::Development.enabled(true));
        assert!(!AxApiResponseValidationMode::Development.enabled(false));
        assert!(AxApiResponseValidationMode::Always.enabled(false));
        assert!(!AxApiResponseValidationMode::Off.enabled(true));
    }

    #[test]
    fn validates_declared_api_response_bytes() {
        let context = AxDataContext::new().with_record(
            AxRecordType::new("Post")
                .field("title", AxType::String)
                .field("published", AxType::Bool),
        );

        validate_api_response_bytes(
            200,
            "application/json; charset=utf-8",
            br#"[{"title":"Axonyx","published":true}]"#,
            "Post[]",
            &context,
        )
        .expect("matching response should pass");

        validate_api_response_bytes(200, "application/json", b"null", "Post?", &context)
            .expect("nullable shorthand should accept null");
        validate_api_response_bytes(
            200,
            "application/json",
            br#"{"title":"Axonyx","published":true}"#,
            "Post?",
            &context,
        )
        .expect("nullable shorthand should accept its inner record");

        let error = validate_api_response_bytes(
            200,
            "application/json",
            br#"[{"title":"Axonyx","published":"yes"}]"#,
            "Post[]",
            &context,
        )
        .expect_err("mismatched response should fail");
        assert!(error.to_string().contains("$[0].published"));

        assert!(
            validate_api_response_bytes(404, "text/plain", b"not found", "Post[]", &context,)
                .is_ok()
        );
        assert!(validate_api_response_bytes(204, "text/plain", b"", "Post[]", &context).is_ok());
    }

    #[test]
    fn preview_api_response_validation_returns_a_safe_500() {
        let mut store = AxPreviewStore::default();
        let request = server::AxHttpRequest::new("GET", "/api/posts");
        let response = execute_preview_route_request_sources_validated(
            &[r#"
route GET "/api/posts" -> String {
  return json(7)
}
"#],
            &request,
            true,
            &mut store,
        )
        .expect("route should execute")
        .expect("route should match");

        assert_eq!(response.status, 500);
        assert_eq!(response.content_type, "application/json; charset=utf-8");
        assert_eq!(
            response.body,
            br#"{"error":"internal_server_error","message":"API response did not satisfy its declared contract."}"#
        );
    }

    #[test]
    fn preview_session_actions_issue_and_clear_server_cookies() {
        let runtime = backend::runtime_from_env(
            backend::AxEnv::new()
                .with_secret("db_driver", "memory")
                .with_secret("session_key", "preview-session-secret")
                .with_secret("session_cookie_secure", "false"),
        )
        .expect("memory runtime should initialize");
        let source = r#"action Login(userId: String) {
  Session.create(input.userId, { role: "editor" })
  return ok
}

action Logout() {
  Session.destroy()
  return ok
}"#;
        let mut store = AxPreviewStore::default();
        let login = execute_preview_action_sources_with_runtime(
            &[source],
            "Login",
            &BTreeMap::from([("userId".to_string(), "user-42".to_string())]),
            &runtime,
            &mut store,
        )
        .expect("login action should execute");
        assert_eq!(login.cookies.len(), 1);
        assert!(login.cookies[0].http_only);

        let request = server::AxHttpRequest::new("POST", "/logout").with_header(
            "Cookie",
            format!("{}={}", login.cookies[0].name, login.cookies[0].value),
        );
        let logout = execute_preview_action_request_sources_with_runtime_and_storage(
            &[source],
            "Logout",
            &request,
            &runtime,
            &server::AxUnavailableFileStorage,
            &mut store,
        )
        .expect("logout action should execute");
        assert_eq!(logout.cookies.len(), 1);
        assert_eq!(logout.cookies[0].max_age, Some(0));
        assert!(backend::AxSessionExecutor::load_session(&runtime, &request)
            .expect("session store should remain readable")
            .is_none());
    }

    #[test]
    fn form_and_query_decoding_preserve_utf8_without_percent_slice_panics() {
        let text = "\u{10c}\u{107} A\u{1f525}";
        let encoded = "%C4%8C%C4%87+A%F0%9F%94%A5";
        assert_eq!(url_decode(encoded), text);
        assert_eq!(url_decode(text), text);
        assert_eq!(url_decode("%\u{10c}"), "%\u{10c}");
        assert_eq!(url_decode("%FF"), "\u{fffd}");
        let request = server::AxHttpRequest::new("POST", "/")
            .with_body(format!("name={encoded}").into_bytes());
        assert_eq!(request.form_value("name").as_deref(), Some(text));
    }

    #[test]
    fn backend_null_length_and_record_index_have_explicit_semantics() {
        let env = backend::AxEnv::new();
        let scope = BTreeMap::from([
            ("name".to_string(), AxValue::String("A\u{1f525}".into())),
            (
                "items".to_string(),
                AxValue::List(vec![AxValue::Bool(true)]),
            ),
            (
                "user".to_string(),
                AxValue::record([("role", AxValue::String("admin".into()))]),
            ),
            ("missing".to_string(), AxValue::Null),
        ]);
        for (expression, expected) in [
            ("__ax_length(&(name))?", AxValue::Number(3)),
            ("__ax_length(&(items))?", AxValue::Number(1)),
            ("__ax_is_null(&(missing))?", AxValue::Bool(true)),
            ("!__ax_is_null(&(user))?", AxValue::Bool(true)),
            (
                "user[\"role\".to_string()]",
                AxValue::String("admin".into()),
            ),
            ("user[\"unknown\".to_string()]", AxValue::Null),
            ("missing == serde_json::Value::Null", AxValue::Bool(true)),
            ("user != serde_json::Value::Null", AxValue::Bool(true)),
        ] {
            assert_eq!(
                eval_preview_expr(&AxRustExpr::new(expression), &scope, &env).unwrap(),
                expected,
                "{expression}"
            );
        }
        assert!(eval_preview_expr(&AxRustExpr::new("!missing"), &scope, &env).is_err());
        assert!(
            eval_preview_expr(&AxRustExpr::new("__ax_length(&(true))?"), &scope, &env).is_err()
        );
    }

    #[test]
    fn action_query_uses_explicit_arguments_not_forged_page_path() {
        let source = r#"
query findPost(slug: String) -> String {
  return input.slug
}
action Find(slug: String) {
  data post = findPost(input.slug)
  return json(post)
}
"#;
        let request = server::AxHttpRequest::new("POST", "/__axonyx/action?path=/posts/forged")
            .with_body(b"slug=explicit".to_vec());
        let result = execute_preview_action_request_sources_with_storage(
            &[source],
            "Find",
            &request,
            &server::AxUnavailableFileStorage,
            &mut AxPreviewStore::default(),
        )
        .unwrap();
        assert_eq!(result.value, AxValue::String("explicit".into()));
        assert!(execute_preview_action_sources(
            &[source],
            "Find",
            &BTreeMap::from([("slug".into(), "explicit".into())]),
            &mut AxPreviewStore::default()
        )
        .is_err());
    }

    #[test]
    fn action_query_loads_trusted_session_even_when_only_query_uses_auth() {
        let runtime = backend::runtime_from_env(
            backend::AxEnv::new()
                .with_secret("db_driver", "memory")
                .with_secret("session_key", "test-action-query-secret")
                .with_secret("session_cookie_secure", "false"),
        )
        .unwrap();
        let source = r#"
query loadOwner() -> String {
  require Auth.subject else forbidden()
  return Auth.subject
}
action Login() {
  Session.create("owner-42", {})
  return ok()
}
action Read() {
  data owner = loadOwner()
  return json(owner)
}
"#;
        let mut store = AxPreviewStore::default();
        let login = execute_preview_action_sources_with_runtime(
            &[source],
            "Login",
            &BTreeMap::new(),
            &runtime,
            &mut store,
        )
        .unwrap();
        let request = server::AxHttpRequest::new("POST", "/__axonyx/action").with_header(
            "Cookie",
            format!("{}={}", login.cookies[0].name, login.cookies[0].value),
        );
        let value = execute_preview_action_request_sources_with_runtime_and_storage(
            &[source],
            "Read",
            &request,
            &runtime,
            &server::AxUnavailableFileStorage,
            &mut store,
        )
        .unwrap();
        assert_eq!(value.value, AxValue::String("owner-42".into()));
        let forged = server::AxHttpRequest::new("POST", "/__axonyx/action?path=/admin")
            .with_header("Cookie", "session=forged");
        let error = execute_preview_action_request_sources_with_runtime_and_storage(
            &[source],
            "Read",
            &forged,
            &runtime,
            &server::AxUnavailableFileStorage,
            &mut store,
        )
        .unwrap_err();
        assert!(matches!(error, PreviewError::AccessDenied { status: 403 }));
    }

    #[test]
    fn preview_auth_subject_loads_the_verified_server_session() {
        let runtime = backend::runtime_from_env(
            backend::AxEnv::new()
                .with_secret("db_driver", "memory")
                .with_secret("session_key", "preview-session-secret")
                .with_secret("session_cookie_secure", "false"),
        )
        .expect("memory runtime should initialize");
        let login_source = r#"action Login(userId: String) {
  Session.create(input.userId, { role: "editor" })
  return ok
}"#;
        let mut store = AxPreviewStore::default();
        let login_request =
            server::AxHttpRequest::new("POST", "/login").with_body(b"userId=user-42".to_vec());
        let login = execute_preview_action_request_sources_with_runtime_and_storage(
            &[login_source],
            "Login",
            &login_request,
            &runtime,
            &server::AxUnavailableFileStorage,
            &mut store,
        )
        .expect("login should create a session");
        let cookie = &login.cookies[0];
        let authenticated = server::AxHttpRequest::new("GET", "/api/account")
            .with_header("Cookie", format!("{}={}", cookie.name, cookie.value));
        let loader = "query loadIdentity() {\n  require Auth.subject else error(\"private policy\")\n  return Auth.subject\n}";
        let page =
            "page Account() { data identity = loadIdentity()\n return ASX { <p>{identity}</p> } }";
        let html = preview_ax_route_with_http_request_and_runtime_and_imports(
            &[],
            &[loader],
            &[],
            page,
            &authenticated,
            &BTreeMap::new(),
            &runtime,
            &store,
            &|_: &str| None,
        )
        .unwrap();
        assert!(html.contains("user-42"));
        assert!(!html.contains(&cookie.value));
        let credential_page = "page Account() { data identity = loadIdentity()\n return ASX { <p>{Auth.session}</p> } }";
        assert!(
            preview_ax_route_with_http_request_and_runtime_and_imports(
                &[],
                &[loader],
                &[],
                credential_page,
                &authenticated,
                &BTreeMap::new(),
                &runtime,
                &store,
                &|_: &str| None,
            )
            .is_err(),
            "backend credentials must not become page markup scope"
        );
        let forged = server::AxHttpRequest::new("GET", "/api/account?subject=user-42")
            .with_header("X-User-Id", "user-42");
        let error = preview_ax_route_with_http_request_and_runtime_and_imports(
            &[],
            &[loader],
            &[],
            page,
            &forged,
            &BTreeMap::new(),
            &runtime,
            &store,
            &|_: &str| None,
        )
        .unwrap_err();
        assert!(matches!(error, PreviewError::AccessDenied { status: 401 }));
        let route_source = r#"
route GET "/api/account"
  require Auth.subject else redirect("/login")
  return json(Auth.subject)
"#;

        let response = execute_preview_route_request_sources_with_runtime(
            &[route_source],
            &authenticated,
            &runtime,
            &mut store,
        )
        .expect("protected route should execute")
        .expect("protected route should match");
        assert_eq!(response.status, 200);
        assert_eq!(response.body, br#""user-42""#);

        let anonymous = server::AxHttpRequest::new("GET", "/api/account");
        let response = execute_preview_route_request_sources_with_runtime(
            &[route_source],
            &anonymous,
            &runtime,
            &mut store,
        )
        .expect("anonymous route should execute")
        .expect("anonymous route should match");
        assert_eq!(response.status, 303);
        assert_eq!(
            response.headers.get("Location").map(String::as_str),
            Some("/login")
        );
    }

    #[test]
    fn preview_route_resolves_a_typed_user_from_the_authenticated_subject() {
        let database_path = std::env::temp_dir().join(format!(
            "axonyx-auth-user-resolver-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time should be valid")
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&database_path);
        let connection = rusqlite::Connection::open(&database_path)
            .expect("user resolver sqlite database should open");
        connection
            .execute_batch(
                "create table users (id text primary key, email text not null);
                 insert into users (id, email) values ('user-42', 'foundry@example.com');",
            )
            .expect("user fixture should seed");
        drop(connection);
        let runtime = backend::runtime_from_env(
            backend::AxEnv::new()
                .with_secret("db_dialect", "sqlite")
                .with_secret("db_url", database_path.to_string_lossy())
                .with_secret("session_key", "preview-session-secret")
                .with_secret("session_cookie_secure", "false"),
        )
        .expect("sqlite runtime should initialize");

        let login_source = r#"action Login(userId: String) {
  Session.create(input.userId, { role: "editor" })
  return ok
}"#;
        let mut store = AxPreviewStore::default();
        let login_request =
            server::AxHttpRequest::new("POST", "/login").with_body(b"userId=user-42".to_vec());
        let login = execute_preview_action_request_sources_with_runtime_and_storage(
            &[login_source],
            "Login",
            &login_request,
            &runtime,
            &server::AxUnavailableFileStorage,
            &mut store,
        )
        .expect("login should create a session");
        let cookie = &login.cookies[0];
        let authenticated = server::AxHttpRequest::new("GET", "/api/me")
            .with_header("Cookie", format!("{}={}", cookie.name, cookie.value));
        let route_source = r#"
type User {
  id: String
  email: String
}

query resolveUser(subject: String) -> User? {
  return db.users.where({ id: input.subject }).first()
}

route GET "/api/me" -> User {
  require Auth.subject else redirect("/login")
  data user = resolveUser(Auth.subject)
  require user else notFound()
  return json(user)
}
"#;

        let response = execute_preview_route_request_sources_with_runtime_validated(
            &[route_source],
            &authenticated,
            &runtime,
            true,
            &mut store,
        )
        .expect("typed user route should execute")
        .expect("typed user route should match");
        assert_eq!(response.status, 200);
        let body: serde_json::Value =
            serde_json::from_slice(&response.body).expect("user response should be JSON");
        assert_eq!(body["id"], "user-42");
        assert_eq!(body["email"], "foundry@example.com");
        drop(runtime);
        std::fs::remove_file(database_path).expect("resolver database should clean up");
    }
}
