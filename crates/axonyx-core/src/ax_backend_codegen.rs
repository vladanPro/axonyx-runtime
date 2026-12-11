use thiserror::Error;

use crate::ax_backend_lowering::prelude::*;
use crate::ax_backend_parser::{parse_backend_ax, AxBackendParseError};
use crate::ax_types::prelude::AxType;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum AxBackendCodegenError {
    #[error("Native.privateResponse or Native.publicResponse requires a final return in a GET route declared -> Binary, a literal registered name and one payload; Binary routes cannot set headers/cookies, mutate sessions or use other returns")]
    InvalidPrivateResponse,
    #[error("invalid declared Domain function call or argument count")]
    InvalidDomainFunctionCall,
    #[error("Native.call requires a literal registered function name and one payload in a backend data binding")]
    InvalidNativeCall,
    #[error("Uuid.new requires no arguments and is only supported in action/route data bindings")]
    InvalidUuidNewCall,
    #[error("Password.hash requires exactly one String argument")]
    InvalidPasswordHashArguments,
    #[error("Password.hash is only supported in action/route data bindings; found in `{handler}`")]
    PasswordHashOutsideRequestHandler { handler: String },
    #[error("Login.throttle must be a route/action before hook with (String key, literal attempts 1..1000, literal seconds 1..86400)")]
    InvalidLoginThrottleHook,
    #[error("Password.verify requires exactly two String arguments")]
    InvalidPasswordVerifyArguments,
    #[error("Password.verifyOptional requires (String password, optionalRecord?.stringField) before narrowing the record")]
    InvalidOptionalPasswordVerifyArguments,
    #[error(
        "Password.verify is only supported in action/route data bindings; found in `{handler}`"
    )]
    PasswordVerifyOutsideRequestHandler { handler: String },
    #[error("route path is required to generate a route handler")]
    MissingRoutePath,
    #[error("domain helper `{function}` parameter `{field}` cannot be optional or defaulted yet")]
    UnsupportedFunctionDefaultInput { function: String, field: String },
    #[error("domain helper `{function}` cannot use query-backed data binding `{binding}` yet")]
    UnsupportedFunctionQueryBinding { function: String, binding: String },
    #[error("duplicate backend type declaration `{name}`")]
    DuplicateType { name: String },
    #[error("literal union `{name}` has unsupported value `{literal}`; use ASCII letters, numbers, `-`, or `_`")]
    InvalidLiteralUnionValue { name: String, literal: String },
    #[error("literal union `{name}` values `{first}` and `{second}` lower to the same Rust variant `{variant}`")]
    DuplicateLiteralUnionVariant {
        name: String,
        first: String,
        second: String,
        variant: String,
    },
    #[error("unknown backend type `{target}` referenced by `{record}.{field}`")]
    UnknownTypeReference {
        record: String,
        field: String,
        target: String,
    },
    #[error("backend type `{record}.{field}` cannot use `{ty}` as a Rust data contract")]
    UnsupportedContractType {
        record: String,
        field: String,
        ty: String,
    },
    #[error("recursive backend type contract detected through `{name}`")]
    RecursiveType { name: String },
    #[error("backend type `{record}.{field}` cannot use `{ty}` as an ordered collection key")]
    UnsupportedOrderedType {
        record: String,
        field: String,
        ty: String,
    },
    #[error("domain helper `{function}` has invalid return type `{ty}`")]
    InvalidFunctionReturnType { function: String, ty: String },
    #[error("domain helper `{function}` cannot return `{ty}` from the Rust backend")]
    UnsupportedFunctionReturnType { function: String, ty: String },
    #[error(
        "Auth.subject is only supported inside server actions, routes and request-bound loaders; found in `{handler}`"
    )]
    AuthSubjectOutsideRequestHandler { handler: String },
    #[error(
        "query function `{query}` can only be called from a route/action data binding; found in `{handler}`"
    )]
    QueryCallOutsideRequestHandler { query: String, handler: String },
    #[error("request record input `{handler}.{field}` is not supported: {reason}")]
    UnsupportedRequestRecordInput {
        handler: String,
        field: String,
        reason: String,
    },
    #[error("action `{handler}` cannot use `{scope}.*`: the action transport has no page route context; declare an action input and authorize the resource on the server")]
    ActionContextUnavailable { handler: String, scope: String },
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum AxBackendCompileError {
    #[error("backend parse failed: {0}")]
    Parse(#[from] AxBackendParseError),
    #[error("backend lowering failed: {0}")]
    Lower(#[from] AxBackendLowerError),
    #[error("backend code generation failed: {0}")]
    Codegen(#[from] AxBackendCodegenError),
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum AxBackendBundleError {
    #[error("backend source `{name}` failed to compile: {source}")]
    Source {
        name: String,
        #[source]
        source: Box<AxBackendCompileError>,
    },
}

struct AxBackendRenderContext<'a> {
    records: &'a [AxRecordPlan],
    handlers: &'a [AxHandlerPlan],
    functions: &'a [AxFunctionPlan],
    record_names: &'a std::collections::BTreeSet<String>,
}

pub fn generate_backend_module(plan: &AxBackendPlan) -> Result<String, AxBackendCodegenError> {
    let mut out = String::new();
    let record_names = plan
        .types
        .iter()
        .map(|record| record.name.clone())
        .collect::<std::collections::BTreeSet<_>>();
    let context = AxBackendRenderContext {
        records: &plan.types,
        handlers: &plan.handlers,
        functions: &plan.functions,
        record_names: &record_names,
    };
    out.push_str("// @generated by Axonyx backend draft codegen\n");
    out.push_str("#![allow(dead_code, non_snake_case, unused_variables)]\n\n");
    out.push_str("use std::collections::BTreeMap;\n\n");
    out.push_str("use axonyx_runtime::backend_prelude::*;\n");
    out.push_str("use axonyx_runtime::server_prelude::*;\n");
    out.push_str("use serde_json::{json, Value};\n\n");
    out.push_str(BACKEND_ADDITION_HELPER);
    out.push_str(BACKEND_LENGTH_HELPER);
    out.push_str(BACKEND_OPTIONAL_JSON_HELPER);

    validate_type_contracts(&plan.types, &plan.literal_unions)?;
    validate_request_record_inputs(plan)?;
    validate_private_responses(plan)?;
    validate_action_context(plan)?;
    for literal_union in &plan.literal_unions {
        out.push_str(&render_literal_union_type(literal_union)?);
        out.push('\n');
    }
    for record in &plan.types {
        out.push_str(&render_record_type(record)?);
        out.push('\n');
    }

    out.push_str("fn __ax_finalize_response(mut response: AxHttpResponse, headers: BTreeMap<String, String>, cookies: Vec<AxCookie>) -> AxHttpResponse {\n");
    out.push_str("    for (name, value) in headers {\n");
    out.push_str("        response = response.with_header(name, value);\n");
    out.push_str("    }\n");
    out.push_str("    for cookie in cookies {\n");
    out.push_str("        response = response.with_cookie(cookie);\n");
    out.push_str("    }\n");
    out.push_str("    response\n");
    out.push_str("}\n\n");
    out.push_str("fn __ax_action_payload(payload: Value, patches: Vec<Value>, invalidations: Vec<Value>, redirect: Option<String>, redirect_fallback: bool) -> Value {\n");
    out.push_str("    json!({ \"ok\": true, \"redirect\": redirect, \"redirectFallback\": redirect_fallback, \"value\": payload, \"patches\": patches, \"invalidations\": invalidations, \"refreshes\": [] })\n");
    out.push_str("}\n\n");
    out.push_str("fn __ax_action_error_payload(message: String, value: Value, status: u16, redirect: Option<String>) -> Value {\n");
    out.push_str("    json!({ \"ok\": false, \"redirect\": redirect, \"error\": { \"message\": message, \"status\": status, \"value\": value }, \"patches\": [], \"invalidations\": [], \"refreshes\": [] })\n");
    out.push_str("}\n\n");
    out.push_str("fn __ax_truthy(value: &Value) -> bool {\n");
    out.push_str("    match value { Value::Null => false, Value::Bool(value) => *value, Value::Number(_) => true, Value::String(value) => !value.is_empty(), Value::Array(items) => !items.is_empty(), Value::Object(fields) => !fields.is_empty() }\n");
    out.push_str("}\n\n");
    out.push_str("fn __ax_push_invalidation(invalidations: &mut Vec<Value>, target: String, explicit: bool) {\n");
    out.push_str("    let normalized = { let value = target.trim().trim_matches('\\\"').trim_matches('/'); if value.is_empty() { \"root\".to_string() } else { value.replace('/', \".\") } };\n");
    out.push_str("    let value = json!({ \"target\": target, \"queryKey\": [normalized] });\n");
    out.push_str("    let position = invalidations.iter().position(|item| item.get(\"queryKey\") == value.get(\"queryKey\"));\n");
    out.push_str("    match (position, explicit) { (Some(index), true) => invalidations[index] = value, (None, _) => invalidations.push(value), _ => {} }\n");
    out.push_str("}\n\n");
    out.push_str(
        "fn __ax_request_input_field(request: &AxHttpRequest, name: &str) -> Option<String> {\n",
    );
    out.push_str("    request.form_value(name).or_else(|| request.json_field_string(name))\n");
    out.push_str("}\n\n");
    out.push_str("fn __ax_loader_input_field(request: &AxHttpRequest, args: &[Value], index: usize, name: &str) -> Option<String> {\n");
    out.push_str("    args.get(index).and_then(|value| match value { Value::Null => None, Value::String(value) => Some(value.clone()), Value::Bool(value) => Some(value.to_string()), Value::Number(value) => Some(value.to_string()), Value::Array(_) | Value::Object(_) => Some(value.to_string()) }).or_else(|| __ax_request_input_field(request, name))\n");
    out.push_str("}\n\n");

    for function in &plan.functions {
        out.push_str(&render_function_fn(function, &context)?);
        out.push('\n');
    }

    for handler in &plan.handlers {
        validate_login_throttle_hooks(handler)?;
        if let Some(input) = handler_input_fields(handler) {
            out.push_str(&render_input_struct(handler, input));
            out.push('\n');
        }

        out.push_str(&render_handler_fn(handler, &plan.globals, &context)?);
        out.push('\n');
    }

    out.push_str(&render_compiled_dispatchers(plan));

    Ok(out)
}

pub fn validate_action_context(plan: &AxBackendPlan) -> Result<(), AxBackendCodegenError> {
    for handler in &plan.handlers {
        let AxHandlerKind::Action { input, .. } = &handler.kind else {
            continue;
        };
        for scope in ["params", "query"] {
            if input
                .iter()
                .filter_map(|field| field.default.as_ref())
                .any(|value| ax_expr_uses_context_member(value, scope))
                || ax_steps_use_context_member(
                    plan.globals.iter().chain(handler.steps.iter()),
                    scope,
                )
            {
                return Err(AxBackendCodegenError::ActionContextUnavailable {
                    handler: handler.name.clone(),
                    scope: scope.to_string(),
                });
            }
        }
    }
    Ok(())
}

fn render_function_fn(
    function: &AxFunctionPlan,
    context: &AxBackendRenderContext<'_>,
) -> Result<String, AxBackendCodegenError> {
    if ax_steps_use_auth_subject(function.steps.iter()) {
        return Err(AxBackendCodegenError::AuthSubjectOutsideRequestHandler {
            handler: function.name.clone(),
        });
    }
    for field in &function.input {
        if field.optional || field.default.is_some() {
            return Err(AxBackendCodegenError::UnsupportedFunctionDefaultInput {
                function: function.name.clone(),
                field: field.name.clone(),
            });
        }
    }

    let params = function
        .input
        .iter()
        .map(|field| {
            let rust_ty = if context.record_names.contains(&field.rust_ty) {
                format!("&{}", field.rust_ty)
            } else {
                map_backend_return_type(&field.rust_ty, &function.name)?
            };
            Ok(format!("{}: {rust_ty}", field.name))
        })
        .collect::<Result<Vec<_>, AxBackendCodegenError>>()?
        .join(", ");
    let returns = function
        .returns
        .as_deref()
        .map(|ty| map_backend_return_type(ty, &function.name))
        .transpose()?
        .unwrap_or_else(|| "Value".to_string());

    let visibility = if function.exported { "pub " } else { "" };
    let mut out = format!(
        "{visibility}fn {}({params}) -> Result<{returns}, AxRuntimeError> {{\n",
        function.name
    );
    for step in &function.steps {
        let step = render_function_step(step, &returns, &function.name, context)?;
        let step = rewrite_optional_json_members(&step, &std::collections::BTreeSet::new());
        out.push_str(
            &crate::ax_domain_codegen::rewrite_calls(
                &step,
                context.functions,
                context.record_names,
            )
            .map_err(|_| AxBackendCodegenError::InvalidDomainFunctionCall)?,
        );
    }
    if !function
        .steps
        .iter()
        .any(|step| matches!(step, AxStepPlan::Return(_)))
    {
        if context.record_names.contains(&returns) {
            out.push_str(
                "    Err(AxRuntimeError::message(\"domain helper has no record return value\"))\n",
            );
        } else {
            out.push_str(&format!(
                "    Ok({})\n",
                default_function_return_expr(&returns)
            ));
        }
    }
    out.push_str("}\n");
    Ok(out)
}

fn render_function_step(
    step: &AxStepPlan,
    returns: &str,
    function: &str,
    context: &AxBackendRenderContext<'_>,
) -> Result<String, AxBackendCodegenError> {
    if let AxStepPlan::Hook { value, .. } = step {
        if parse_login_throttle_hook(&value.code)?.is_some() {
            return Err(AxBackendCodegenError::InvalidLoginThrottleHook);
        }
    }
    match step {
        AxStepPlan::Let { binding, value } => {
            let expression = render_function_value_plan(value, function, binding)?;
            let expression = strip_wrapping_parentheses(&expression).unwrap_or(&expression);
            Ok(format!("    let {binding} = {expression};\n"))
        }
        AxStepPlan::Return(value) => Ok(render_function_return(value, returns, context)),
        other => Ok(format!("    // unsupported domain fn step: {other:?}\n")),
    }
}

fn render_function_value_plan(
    value: &AxValuePlan,
    function: &str,
    binding: &str,
) -> Result<String, AxBackendCodegenError> {
    match value {
        AxValuePlan::Call { path, .. } if path == &["Native", "privateResponse"] => {
            Err(AxBackendCodegenError::InvalidPrivateResponse)
        }
        AxValuePlan::Call { path, .. } if path == &["Native", "publicResponse"] => {
            Err(AxBackendCodegenError::InvalidPrivateResponse)
        }
        AxValuePlan::Expr(expr) => Ok(render_owned_expr(expr)),
        AxValuePlan::Call { path, .. } if path == &["Native", "call"] => {
            Err(AxBackendCodegenError::InvalidNativeCall)
        }
        AxValuePlan::Call { path, .. } if path == &["Uuid", "new"] => {
            Err(AxBackendCodegenError::InvalidUuidNewCall)
        }
        AxValuePlan::Call { path, .. } if path == &["Password", "hash"] => {
            Err(AxBackendCodegenError::PasswordHashOutsideRequestHandler {
                handler: function.to_string(),
            })
        }
        AxValuePlan::Call { path, .. }
            if path == &["Password", "verify"] || path == &["Password", "verifyOptional"] =>
        {
            Err(AxBackendCodegenError::PasswordVerifyOutsideRequestHandler {
                handler: function.to_string(),
            })
        }
        AxValuePlan::Call { path, args } => Ok(render_call_expr(path, args)),
        AxValuePlan::Query(_) | AxValuePlan::StorageSave { .. } => {
            Err(AxBackendCodegenError::UnsupportedFunctionQueryBinding {
                function: function.to_string(),
                binding: binding.to_string(),
            })
        }
    }
}

/// Validate both isolated binary HTTP channels independently of Rust emission.
/// The legacy function/error names are retained for existing Rust callers.
pub fn validate_private_responses(plan: &AxBackendPlan) -> Result<(), AxBackendCodegenError> {
    let invalid = || AxBackendCodegenError::InvalidPrivateResponse;
    if plan.globals.iter().any(embedded_binary_step)
        || plan.functions.iter().any(|function| {
            function.steps.iter().any(embedded_binary_step)
                || function.input.iter().any(binary_default)
        })
        || plan.handlers.iter().any(|handler| {
            handler.steps.iter().any(embedded_binary_step)
                || match &handler.kind {
                    AxHandlerKind::Route { input, .. }
                    | AxHandlerKind::Loader { input, .. }
                    | AxHandlerKind::Action { input, .. } => input.iter().any(binary_default),
                    AxHandlerKind::Job => false,
                }
        })
    {
        return Err(invalid());
    }
    let has_private = |step: &AxStepPlan| {
        matches!(
            step,
            AxStepPlan::Return(AxReturnPlan::PrivateResponse { .. })
                | AxStepPlan::Return(AxReturnPlan::PublicResponse { .. })
                | AxStepPlan::Require {
                    fallback: Some(
                        AxReturnPlan::PrivateResponse { .. } | AxReturnPlan::PublicResponse { .. }
                    ),
                    ..
                }
        )
    };
    if plan.types.iter().any(|ty| ty.name == "Binary")
        || plan.literal_unions.iter().any(|ty| ty.name == "Binary")
        || plan.globals.iter().any(has_private)
        || plan
            .functions
            .iter()
            .any(|function| function.steps.iter().any(has_private))
    {
        return Err(invalid());
    }
    for handler in &plan.handlers {
        let binary = matches!(&handler.kind, AxHandlerKind::Route { method, returns: Some(contract), .. } if method == "GET" && contract == "Binary");
        let declares_binary = matches!(&handler.kind, AxHandlerKind::Route { returns: Some(contract), .. } | AxHandlerKind::Loader { returns: Some(contract), .. } | AxHandlerKind::Action { returns: Some(contract), .. } if contract == "Binary");
        if declares_binary && !binary {
            return Err(invalid());
        }
        if handler.steps.iter().any(has_private) && !binary {
            return Err(invalid());
        }
        if !binary {
            continue;
        }
        if plan
            .globals
            .iter()
            .any(|step| !matches!(step, AxStepPlan::Let { .. }))
        {
            return Err(invalid());
        }
        let Some(AxStepPlan::Return(
            AxReturnPlan::PrivateResponse { args } | AxReturnPlan::PublicResponse { args },
        )) = handler.steps.last()
        else {
            return Err(invalid());
        };
        crate::ax_native::native_call_name(args).ok_or_else(invalid)?;
        render_native_payload(&args[1]).map_err(|_| invalid())?;
        for step in &handler.steps[..handler.steps.len() - 1] {
            if !matches!(step, AxStepPlan::Let { .. } | AxStepPlan::Require { .. })
                || has_private(step)
            {
                return Err(invalid());
            }
            if matches!(step, AxStepPlan::Require { fallback, .. } if !matches!(fallback, Some(AxReturnPlan::Forbidden) | Some(AxReturnPlan::NotFound)))
            {
                return Err(invalid());
            }
        }
    }
    Ok(())
}

fn binary_default(field: &AxFieldPlan) -> bool {
    field.default.as_ref().is_some_and(embedded_binary_expr)
}

// Inspect token structure, not substrings: strings/comments mentioning a binary
// API are data, while a nested call must never become an ordinary Rust value.
fn embedded_binary_expr(expr: &AxRustExpr) -> bool {
    fn scan(tokens: proc_macro2::TokenStream) -> bool {
        use proc_macro2::TokenTree;
        let tokens: Vec<_> = tokens.into_iter().collect();
        tokens.windows(4).any(|window| {
            matches!(&window[0], TokenTree::Ident(name) if name == "Native")
                && matches!(&window[1], TokenTree::Punct(p) if p.as_char() == ':')
                && matches!(&window[2], TokenTree::Punct(p) if p.as_char() == ':')
                && matches!(&window[3], TokenTree::Ident(name) if name == "privateResponse" || name == "publicResponse")
        }) || tokens.into_iter().any(|token| match token {
            TokenTree::Group(group) => scan(group.stream()),
            _ => false,
        })
    }
    expr.code.parse().is_ok_and(scan)
}

fn embedded_binary_return(value: &AxReturnPlan) -> bool {
    match value {
        AxReturnPlan::PrivateResponse { args } | AxReturnPlan::PublicResponse { args } => {
            args.iter().any(embedded_binary_expr)
        }
        AxReturnPlan::Expr(expr) | AxReturnPlan::Json(expr) => embedded_binary_expr(expr),
        AxReturnPlan::Redirect { target, .. } => embedded_binary_expr(target),
        AxReturnPlan::NoContent
        | AxReturnPlan::NotFound
        | AxReturnPlan::Forbidden
        | AxReturnPlan::Ok => false,
    }
}

fn embedded_binary_step(step: &AxStepPlan) -> bool {
    let fields = |fields: &[AxAssignmentPlan]| {
        fields
            .iter()
            .any(|field| embedded_binary_expr(&field.value))
    };
    let filters = |filters: &[AxQueryFilterPlan]| {
        filters
            .iter()
            .any(|filter| embedded_binary_expr(&filter.value))
    };
    match step {
        AxStepPlan::Let { value, .. } => match value {
            AxValuePlan::Expr(expr) => embedded_binary_expr(expr),
            AxValuePlan::Call { path, args } => {
                path == &["Native", "privateResponse"]
                    || path == &["Native", "publicResponse"]
                    || args.iter().any(embedded_binary_expr)
            }
            AxValuePlan::Query(query) => {
                filters(&query.filters)
                    || matches!(&query.source, AxQuerySourcePlan::RawSql { params, .. } if params.iter().any(embedded_binary_expr))
            }
            AxValuePlan::StorageSave { .. } => false,
        },
        AxStepPlan::Transaction { operations } => {
            operations.iter().any(|operation| match operation {
                AxTransactionOperationPlan::Insert { fields: values, .. } => fields(values),
                AxTransactionOperationPlan::Update {
                    fields: values,
                    filters: conditions,
                    ..
                } => fields(values) || filters(conditions),
                AxTransactionOperationPlan::Delete {
                    filters: conditions,
                    ..
                } => filters(conditions),
            })
        }
        AxStepPlan::Insert { fields: values, .. } => fields(values),
        AxStepPlan::Update {
            fields: values,
            filters: conditions,
            ..
        } => fields(values) || filters(conditions),
        AxStepPlan::Delete {
            filters: conditions,
            ..
        } => filters(conditions),
        AxStepPlan::Revalidate { target, .. } => embedded_binary_expr(target),
        AxStepPlan::Patch { signal, value } => {
            embedded_binary_expr(signal) || embedded_binary_expr(value)
        }
        AxStepPlan::Hook { value, .. } => embedded_binary_expr(value),
        AxStepPlan::Header { name, value } | AxStepPlan::Cookie { name, value } => {
            embedded_binary_expr(name) || embedded_binary_expr(value)
        }
        AxStepPlan::ClearCookie { name } => embedded_binary_expr(name),
        AxStepPlan::SessionCreate { subject, data } => {
            embedded_binary_expr(subject) || embedded_binary_expr(data)
        }
        AxStepPlan::Require { value, fallback } => {
            embedded_binary_expr(value) || fallback.as_ref().is_some_and(embedded_binary_return)
        }
        AxStepPlan::Return(value) => embedded_binary_return(value),
        AxStepPlan::Send { payload, .. } => embedded_binary_expr(payload),
        AxStepPlan::SessionDestroy | AxStepPlan::SessionRefresh => false,
    }
}

fn render_function_return(
    value: &AxReturnPlan,
    returns: &str,
    context: &AxBackendRenderContext<'_>,
) -> String {
    match value {
        AxReturnPlan::PrivateResponse { .. } | AxReturnPlan::PublicResponse { .. } => "    return Err(AxRuntimeError::message(\"binary return is not a Domain value\"));\n".into(),
        AxReturnPlan::Expr(expr) | AxReturnPlan::Json(expr) => {
            if context.record_names.contains(returns) {
                format!("    return serde_json::from_value::<{returns}>(json!({})).map_err(|_| AxRuntimeError::message(\"domain helper return does not match declared record\"));\n", render_borrowed_expr(expr))
            } else {
                format!("    return Ok({});\n", coerce_return_expr(expr, returns))
            }
        }
        AxReturnPlan::Ok if context.record_names.contains(returns) => "    return Err(AxRuntimeError::message(\"domain helper has no record return value\"));\n".into(),
        AxReturnPlan::Ok => format!("    return Ok({});\n", default_function_return_expr(returns)),
        AxReturnPlan::NoContent => {
            format!("    return Ok({});\n", default_function_return_expr(returns))
        }
        AxReturnPlan::NotFound => {
            format!("    return Ok({});\n", default_function_return_expr(returns))
        }
        AxReturnPlan::Forbidden => {
            format!("    return Ok({});\n", default_function_return_expr(returns))
        }
        AxReturnPlan::Redirect { .. } => {
            format!("    return Ok({});\n", default_function_return_expr(returns))
        }
    }
}

fn coerce_return_expr(expr: &AxRustExpr, returns: &str) -> String {
    match returns {
        "String" => render_string_expr(expr),
        "Value" => format!("json!({})", render_borrowed_expr(expr)),
        _ => {
            let rendered = render_owned_expr(expr);
            strip_wrapping_parentheses(&rendered)
                .unwrap_or(&rendered)
                .to_string()
        }
    }
}

fn strip_wrapping_parentheses(value: &str) -> Option<&str> {
    let inner = value.strip_prefix('(')?.strip_suffix(')')?;
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;

    for (index, ch) in value.char_indices() {
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == active {
                quote = None;
            }
            continue;
        }
        if matches!(ch, '\'' | '"') {
            quote = Some(ch);
            continue;
        }
        match ch {
            '(' => depth += 1,
            ')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 && index + ch.len_utf8() != value.len() {
                    return None;
                }
            }
            _ => {}
        }
    }

    (depth == 0 && quote.is_none()).then_some(inner)
}

fn default_function_return_expr(returns: &str) -> String {
    match returns {
        "String" => "String::new()".to_string(),
        "bool" => "false".to_string(),
        "i64" | "u64" => "0".to_string(),
        "f64" => "0.0".to_string(),
        "Value" => "Value::Null".to_string(),
        _ => "Default::default()".to_string(),
    }
}

fn map_backend_return_type(ty: &str, function: &str) -> Result<String, AxBackendCodegenError> {
    let normalized = match ty.trim() {
        "string" => "String",
        "bool" | "boolean" | "Boolean" => "Bool",
        "i64" | "int" | "integer" | "Integer" => "Int",
        "f64" | "float" | "number" => "Float",
        "Value" | "JSON" => "Json",
        other => other,
    };
    if normalized == "u64" {
        return Ok("u64".to_string());
    }
    let parsed = AxType::parse_annotation(normalized).map_err(|_| {
        AxBackendCodegenError::InvalidFunctionReturnType {
            function: function.to_string(),
            ty: ty.to_string(),
        }
    })?;
    rust_function_return_type(&parsed, function)
}

fn rust_function_return_type(ty: &AxType, function: &str) -> Result<String, AxBackendCodegenError> {
    let mapped = match ty {
        AxType::String | AxType::DateTime | AxType::Date | AxType::Time | AxType::Uuid => {
            "String".to_string()
        }
        AxType::Number | AxType::Float => "f64".to_string(),
        AxType::Int => "i64".to_string(),
        AxType::Bool => "bool".to_string(),
        AxType::Bytes => "Vec<u8>".to_string(),
        AxType::FileRef => "AxFileRef".to_string(),
        AxType::Json | AxType::Unknown => "Value".to_string(),
        AxType::Void => "()".to_string(),
        AxType::List(inner) => format!("Vec<{}>", rust_function_return_type(inner, function)?),
        AxType::Map(key, value) => format!(
            "BTreeMap<{}, {}>",
            rust_function_return_type(key, function)?,
            rust_function_return_type(value, function)?
        ),
        AxType::Set(inner) => format!(
            "std::collections::BTreeSet<{}>",
            rust_function_return_type(inner, function)?
        ),
        AxType::Optional(inner) => {
            format!("Option<{}>", rust_function_return_type(inner, function)?)
        }
        AxType::Result(ok, error) => format!(
            "Result<{}, {}>",
            rust_function_return_type(ok, function)?,
            rust_function_return_type(error, function)?
        ),
        AxType::Secret(inner) | AxType::Public(inner) => {
            rust_function_return_type(inner, function)?
        }
        AxType::Record(name) => name.clone(),
        AxType::Decimal
        | AxType::File
        | AxType::Never
        | AxType::Signal(_)
        | AxType::Resource(_, _) => {
            return Err(AxBackendCodegenError::UnsupportedFunctionReturnType {
                function: function.to_string(),
                ty: ty.display_name(),
            });
        }
    };
    Ok(mapped)
}

pub fn compile_backend_ax_to_module(input: &str) -> Result<String, AxBackendCompileError> {
    let document = parse_backend_ax(input)?;
    let plan = lower_backend_document(&document)?;
    Ok(generate_backend_module(&plan)?)
}

pub fn compile_backend_sources_to_module(
    sources: &[(&str, &str)],
) -> Result<String, AxBackendBundleError> {
    let mut globals = Vec::new();
    let mut types = Vec::new();
    let mut literal_unions = Vec::new();
    let mut envs = Vec::new();
    let mut functions = Vec::new();
    let mut handlers = Vec::new();

    for (name, input) in sources {
        let document = parse_backend_ax(input).map_err(|source| AxBackendBundleError::Source {
            name: (*name).to_string(),
            source: Box::new(AxBackendCompileError::Parse(source)),
        })?;
        let plan =
            lower_backend_document(&document).map_err(|source| AxBackendBundleError::Source {
                name: (*name).to_string(),
                source: Box::new(AxBackendCompileError::Lower(source)),
            })?;
        envs.extend(plan.envs);
        types.extend(plan.types);
        literal_unions.extend(plan.literal_unions);
        globals.extend(plan.globals);
        functions.extend(plan.functions);
        handlers.extend(plan.handlers);
    }

    generate_backend_module(&AxBackendPlan::with_globals(
        types,
        literal_unions,
        envs,
        globals,
        functions,
        handlers,
    ))
    .map_err(|source| AxBackendBundleError::Source {
        name: "bundle".to_string(),
        source: Box::new(AxBackendCompileError::Codegen(source)),
    })
}

fn validate_type_contracts(
    types: &[AxRecordPlan],
    literal_unions: &[AxLiteralUnionPlan],
) -> Result<(), AxBackendCodegenError> {
    let mut names = std::collections::BTreeSet::new();
    for record in types {
        if !names.insert(record.name.as_str()) {
            return Err(AxBackendCodegenError::DuplicateType {
                name: record.name.clone(),
            });
        }
    }
    for literal_union in literal_unions {
        if !names.insert(literal_union.name.as_str()) {
            return Err(AxBackendCodegenError::DuplicateType {
                name: literal_union.name.clone(),
            });
        }
        literal_union_variants(literal_union)?;
    }

    for record in types {
        for field in &record.fields {
            validate_type_references(&field.ty, record, field, &names)?;
        }
    }

    for record in types {
        let mut path = Vec::new();
        validate_no_recursive_type(&record.name, &record.name, types, &mut path)?;
    }
    Ok(())
}

pub fn validate_request_record_inputs(plan: &AxBackendPlan) -> Result<(), AxBackendCodegenError> {
    for handler in &plan.handlers {
        let input = match &handler.kind {
            AxHandlerKind::Action { input, .. } | AxHandlerKind::Route { input, .. } => input,
            _ => continue,
        };
        for field in input {
            let Some(record) = plan
                .types
                .iter()
                .find(|record| record.name == field.rust_ty)
            else {
                continue;
            };
            let reason = if field.optional || field.default.is_some() {
                Some("the record itself must be required and have no default".to_string())
            } else {
                unsupported_record_input_field(record, plan, 0)
            };
            if let Some(reason) = reason {
                return Err(AxBackendCodegenError::UnsupportedRequestRecordInput {
                    handler: handler.name.clone(),
                    field: field.name.clone(),
                    reason,
                });
            }
        }
    }
    Ok(())
}

fn unsupported_record_input_field(
    record: &AxRecordPlan,
    plan: &AxBackendPlan,
    depth: usize,
) -> Option<String> {
    if depth > 64 {
        return Some("record nesting exceeds 64 levels".to_string());
    }
    for field in &record.fields {
        if let Some(ty) = unsupported_record_input_type(&field.ty, plan, depth + 1) {
            return Some(format!("`{}.{}` uses `{ty}`; use String, Bool, Int, Number, Float, date/UUID strings, optional fields, lists, maps or declared records", record.name, field.name));
        }
    }
    None
}

fn unsupported_record_input_type(
    ty: &AxType,
    plan: &AxBackendPlan,
    depth: usize,
) -> Option<String> {
    match ty {
        AxType::String
        | AxType::Bool
        | AxType::Int
        | AxType::Number
        | AxType::Float
        | AxType::DateTime
        | AxType::Date
        | AxType::Time
        | AxType::Uuid => None,
        AxType::Optional(inner) | AxType::List(inner) => {
            unsupported_record_input_type(inner, plan, depth)
        }
        AxType::Map(key, value) => unsupported_record_input_type(key, plan, depth)
            .or_else(|| unsupported_record_input_type(value, plan, depth)),
        AxType::Record(name) if plan.literal_unions.iter().any(|union| union.name == *name) => None,
        AxType::Record(name) => plan
            .types
            .iter()
            .find(|record| record.name == *name)
            .map_or_else(
                || Some(ty.display_name()),
                |record| unsupported_record_input_field(record, plan, depth),
            ),
        _ => Some(ty.display_name()),
    }
}

fn render_literal_union_type(
    literal_union: &AxLiteralUnionPlan,
) -> Result<String, AxBackendCodegenError> {
    let visibility = if literal_union.exported { "pub " } else { "" };
    let mut out = format!(
        "#[derive(Debug, Clone, PartialEq, Eq, axonyx_runtime::serde::Serialize, axonyx_runtime::serde::Deserialize)]\n#[serde(crate = \"axonyx_runtime::serde\")]\n{visibility}enum {} {{\n",
        literal_union.name
    );
    for (literal, variant) in literal_union_variants(literal_union)? {
        out.push_str(&format!(
            "    #[serde(rename = {})]\n    {},\n",
            serde_json::to_string(&literal).expect("string serialization cannot fail"),
            variant
        ));
    }
    out.push_str("}\n");
    Ok(out)
}

fn literal_union_variants(
    literal_union: &AxLiteralUnionPlan,
) -> Result<Vec<(String, String)>, AxBackendCodegenError> {
    let mut variants = std::collections::BTreeMap::new();
    let mut lowered = Vec::new();
    for literal in &literal_union.literals {
        let variant = literal_union_variant(literal).ok_or_else(|| {
            AxBackendCodegenError::InvalidLiteralUnionValue {
                name: literal_union.name.clone(),
                literal: literal.clone(),
            }
        })?;
        if let Some(first) = variants.insert(variant.clone(), literal.clone()) {
            return Err(AxBackendCodegenError::DuplicateLiteralUnionVariant {
                name: literal_union.name.clone(),
                first,
                second: literal.clone(),
                variant,
            });
        }
        lowered.push((literal.clone(), variant));
    }
    Ok(lowered)
}

fn literal_union_variant(literal: &str) -> Option<String> {
    if literal.is_empty()
        || literal
            .chars()
            .any(|ch| !ch.is_ascii_alphanumeric() && ch != '-' && ch != '_')
    {
        return None;
    }
    let mut variant = String::new();
    for part in literal.split(['-', '_']).filter(|part| !part.is_empty()) {
        let mut chars = part.chars();
        let first = chars.next()?;
        variant.extend(first.to_uppercase());
        variant.extend(chars);
    }
    if variant.starts_with(|ch: char| ch.is_ascii_digit()) {
        variant.insert(0, 'V');
    }
    (!variant.is_empty()).then_some(variant)
}

fn validate_type_references(
    ty: &AxType,
    record: &AxRecordPlan,
    field: &AxRecordFieldPlan,
    names: &std::collections::BTreeSet<&str>,
) -> Result<(), AxBackendCodegenError> {
    match ty {
        AxType::Record(name) if !names.contains(name.as_str()) => {
            Err(AxBackendCodegenError::UnknownTypeReference {
                record: record.name.clone(),
                field: field.name.clone(),
                target: name.clone(),
            })
        }
        AxType::List(inner)
        | AxType::Set(inner)
        | AxType::Optional(inner)
        | AxType::Secret(inner)
        | AxType::Public(inner)
        | AxType::Signal(inner) => validate_type_references(inner, record, field, names),
        AxType::Map(left, right) | AxType::Result(left, right) | AxType::Resource(left, right) => {
            validate_type_references(left, record, field, names)?;
            validate_type_references(right, record, field, names)
        }
        _ => Ok(()),
    }
}

fn validate_no_recursive_type(
    root: &str,
    current: &str,
    types: &[AxRecordPlan],
    path: &mut Vec<String>,
) -> Result<(), AxBackendCodegenError> {
    if path.iter().any(|name| name == current) {
        return Err(AxBackendCodegenError::RecursiveType {
            name: root.to_string(),
        });
    }
    path.push(current.to_string());
    if let Some(record) = types.iter().find(|record| record.name == current) {
        for field in &record.fields {
            for reference in inline_record_references(&field.ty) {
                validate_no_recursive_type(root, reference, types, path)?;
            }
        }
    }
    path.pop();
    Ok(())
}

fn inline_record_references(ty: &AxType) -> Vec<&str> {
    match ty {
        AxType::Record(name) => vec![name],
        AxType::Optional(inner) | AxType::Secret(inner) | AxType::Public(inner) => {
            inline_record_references(inner)
        }
        AxType::Result(left, right) => {
            let mut references = inline_record_references(left);
            references.extend(inline_record_references(right));
            references
        }
        _ => Vec::new(),
    }
}

fn render_record_type(record: &AxRecordPlan) -> Result<String, AxBackendCodegenError> {
    let visibility = if record.exported { "pub " } else { "" };
    let mut out = format!(
        "#[derive(Debug, Clone, PartialEq, axonyx_runtime::serde::Serialize, axonyx_runtime::serde::Deserialize)]\n#[serde(crate = \"axonyx_runtime::serde\")]\n{visibility}struct {} {{\n",
        record.name
    );
    for field in &record.fields {
        let rust_ty = rust_contract_type(&field.ty, record, field)?;
        out.push_str(&format!("    pub {}: {},\n", field.name, rust_ty));
    }
    out.push_str("}\n");
    Ok(out)
}

fn rust_contract_type(
    ty: &AxType,
    record: &AxRecordPlan,
    field: &AxRecordFieldPlan,
) -> Result<String, AxBackendCodegenError> {
    let mapped = match ty {
        AxType::String | AxType::DateTime | AxType::Date | AxType::Time | AxType::Uuid => {
            "String".to_string()
        }
        AxType::Number | AxType::Float => "f64".to_string(),
        AxType::Decimal => "AxDecimal".to_string(),
        AxType::Int => "i64".to_string(),
        AxType::Bool => "bool".to_string(),
        AxType::Bytes => "Vec<u8>".to_string(),
        AxType::FileRef => "AxFileRef".to_string(),
        AxType::Json | AxType::Unknown => "Value".to_string(),
        AxType::List(inner) => format!("Vec<{}>", rust_contract_type(inner, record, field)?),
        AxType::Optional(inner) => {
            format!("Option<{}>", rust_contract_type(inner, record, field)?)
        }
        AxType::Map(key, value) => {
            validate_ordered_type(key, record, field)?;
            format!(
                "BTreeMap<{}, {}>",
                rust_contract_type(key, record, field)?,
                rust_contract_type(value, record, field)?
            )
        }
        AxType::Set(inner) => {
            validate_ordered_type(inner, record, field)?;
            format!(
                "std::collections::BTreeSet<{}>",
                rust_contract_type(inner, record, field)?
            )
        }
        AxType::Result(ok, error) => format!(
            "Result<{}, {}>",
            rust_contract_type(ok, record, field)?,
            rust_contract_type(error, record, field)?
        ),
        AxType::Secret(inner) | AxType::Public(inner) => rust_contract_type(inner, record, field)?,
        AxType::Record(name) => name.clone(),
        AxType::File
        | AxType::Never
        | AxType::Void
        | AxType::Signal(_)
        | AxType::Resource(_, _) => {
            return Err(AxBackendCodegenError::UnsupportedContractType {
                record: record.name.clone(),
                field: field.name.clone(),
                ty: ty.display_name(),
            });
        }
    };
    Ok(mapped)
}

fn validate_ordered_type(
    ty: &AxType,
    record: &AxRecordPlan,
    field: &AxRecordFieldPlan,
) -> Result<(), AxBackendCodegenError> {
    if matches!(
        ty,
        AxType::String
            | AxType::Int
            | AxType::Decimal
            | AxType::Bool
            | AxType::DateTime
            | AxType::Date
            | AxType::Time
            | AxType::Uuid
    ) {
        return Ok(());
    }
    Err(AxBackendCodegenError::UnsupportedOrderedType {
        record: record.name.clone(),
        field: field.name.clone(),
        ty: ty.display_name(),
    })
}

fn render_input_struct(handler: &AxHandlerPlan, input: &[AxFieldPlan]) -> String {
    let mut out = String::new();
    out.push_str("#[derive(Debug, Clone)]\n");
    out.push_str(&format!(
        "pub struct {} {{\n",
        input_struct_name(&handler.rust_fn)
    ));

    for field in input {
        out.push_str(&format!("    pub {}: {},\n", field.name, field.rust_ty));
    }

    out.push_str("}\n");
    out
}

fn render_handler_fn(
    handler: &AxHandlerPlan,
    globals: &[AxStepPlan],
    context: &AxBackendRenderContext<'_>,
) -> Result<String, AxBackendCodegenError> {
    let uses_auth_subject = ax_steps_use_auth_subject(globals.iter().chain(handler.steps.iter()));
    let request_handler = matches!(
        handler.kind,
        AxHandlerKind::Action { .. } | AxHandlerKind::Route { .. } | AxHandlerKind::Loader { .. }
    );
    if uses_auth_subject && !request_handler {
        return Err(AxBackendCodegenError::AuthSubjectOutsideRequestHandler {
            handler: handler.name.clone(),
        });
    }
    let signature = match &handler.kind {
        AxHandlerKind::Action { input, .. } if input.is_empty() => format!(
            "pub fn {}(runtime: &impl AxBackendRuntime, storage: &impl AxFileStorage, request: &AxHttpRequest) -> AxRuntimeResult<AxActionOutput>",
            handler.rust_fn
        ),
        AxHandlerKind::Action { .. } => format!(
            "pub fn {}(runtime: &impl AxBackendRuntime, storage: &impl AxFileStorage, request: &AxHttpRequest, input: &{}) -> AxRuntimeResult<AxActionOutput>",
            handler.rust_fn,
            input_struct_name(&handler.rust_fn)
        ),
        AxHandlerKind::Loader { input, .. } if input.is_empty() => format!(
            "pub fn {}(runtime: &impl AxBackendRuntime, context: &AxLoaderContext) -> AxRuntimeResult<Value>",
            handler.rust_fn
        ),
        AxHandlerKind::Loader { .. } => format!(
            "pub fn {}(runtime: &impl AxBackendRuntime, context: &AxLoaderContext, input: &{}) -> AxRuntimeResult<Value>",
            handler.rust_fn,
            input_struct_name(&handler.rust_fn)
        ),
        AxHandlerKind::Route { .. } => format!(
            "pub fn {}(runtime: &impl AxBackendRuntime, request: &AxHttpRequest) -> AxRuntimeResult<AxHttpResponse>",
            handler.rust_fn
        ),
        AxHandlerKind::Job => format!(
            "pub fn {}(runtime: &impl AxBackendRuntime) -> AxRuntimeResult<Value>",
            handler.rust_fn
        ),
    };

    let mut out = String::new();
    out.push_str(&signature);
    out.push_str(" {\n");

    if let AxHandlerKind::Route {
        method,
        path,
        input,
        ..
    } = &handler.kind
    {
        if path.is_empty() {
            return Err(AxBackendCodegenError::MissingRoutePath);
        }
        out.push_str(&format!("    // route {method} {path}\n"));
        out.push_str(&format!(
            "    let context = __ax_loader_context({path:?}, request)?;\n"
        ));
        if !input.is_empty() {
            out.push_str(&render_route_input_binding(handler, input, context.records));
        }
    }

    let route_response = matches!(&handler.kind, AxHandlerKind::Route { .. });
    let action_response = matches!(&handler.kind, AxHandlerKind::Action { .. });
    if route_response {
        out.push_str("    let mut __ax_headers: BTreeMap<String, String> = BTreeMap::new();\n");
        out.push_str("    let mut __ax_cookies: Vec<AxCookie> = Vec::new();\n");
    }
    if action_response {
        out.push_str("    let mut __ax_cookies: Vec<AxCookie> = Vec::new();\n");
        out.push_str("    let mut __ax_patches: Vec<Value> = Vec::new();\n");
        out.push_str("    let mut __ax_invalidations: Vec<Value> = Vec::new();\n");
        out.push_str("    let mut __ax_redirect: Option<String> = None;\n");
    }
    if uses_auth_subject {
        if matches!(handler.kind, AxHandlerKind::Loader { .. }) {
            out.push_str("    let request = context.request()?;\n");
        }
        out.push_str("    let __ax_session = runtime.load_session(request)?;\n");
    }
    let mut typed_bindings = std::collections::BTreeMap::new();
    let mut native_bindings = std::collections::BTreeSet::new();
    let mut json_bindings = std::collections::BTreeSet::new();
    for step in globals.iter().chain(handler.steps.iter()) {
        let rendered = render_step(
            step,
            handler,
            route_response,
            action_response,
            &mut typed_bindings,
            context,
        )?;
        let rendered = rewrite_optional_json_members(&rendered, &json_bindings);
        let rendered = crate::ax_domain_codegen::rewrite_calls(
            &rendered,
            context.functions,
            context.record_names,
        )
        .map_err(|_| AxBackendCodegenError::InvalidDomainFunctionCall)?;
        out.push_str(
            &crate::ax_native_codegen::rewrite_members(&rendered, &native_bindings)
                .map_err(|_| AxBackendCodegenError::InvalidNativeCall)?,
        );
        if let AxStepPlan::Let { binding, value } = step {
            let json_binding = matches!(value, AxValuePlan::Query(_))
                || matches!(value, AxValuePlan::Expr(expr) if json_bindings.contains(expr.code.trim()));
            json_bindings.remove(binding);
            if json_binding {
                json_bindings.insert(binding.clone());
            }
            let native = match value {
                AxValuePlan::Call { path, .. } => {
                    path == &["Native", "call"]
                        || (path.len() == 1
                            && context.functions.iter().any(|function| {
                                function.name == path[0]
                                    && function
                                        .returns
                                        .as_ref()
                                        .is_some_and(|ty| context.record_names.contains(ty))
                            }))
                }
                AxValuePlan::Expr(expr) => {
                    crate::ax_native_codegen::is_json_alias(&expr.code, &native_bindings)
                }
                _ => false,
            };
            native_bindings.remove(binding);
            if native {
                native_bindings.insert(binding.clone());
            }
        }
    }

    if !handler
        .steps
        .iter()
        .any(|step| matches!(step, AxStepPlan::Return(_)))
    {
        if route_response {
            out.push_str("    Ok(__ax_finalize_response(AxHttpResponse::json(200, &ok_payload()).map_err(|error| AxRuntimeError::message(error.to_string()))?, __ax_headers, __ax_cookies))\n");
        } else if action_response {
            out.push_str("    Ok(AxActionOutput::new(__ax_action_payload(ok_payload(), __ax_patches, __ax_invalidations, __ax_redirect, true)).with_cookies(__ax_cookies))\n");
        } else {
            out.push_str("    Ok(ok_payload())\n");
        }
    }

    out.push_str("}\n");
    Ok(out)
}

fn render_compiled_dispatchers(plan: &AxBackendPlan) -> String {
    let mut out = String::from(
        r#"fn __ax_request_path(target: &str) -> &str {
    target.split_once('?').map_or(target, |(path, _)| path)
}

fn __ax_route_params(pattern: &str, target: &str) -> Option<BTreeMap<String, String>> {
    let pattern = pattern.trim_matches('/').split('/').filter(|part| !part.is_empty()).collect::<Vec<_>>();
    let target = __ax_request_path(target).trim_matches('/').split('/').filter(|part| !part.is_empty()).collect::<Vec<_>>();
    if pattern.len() != target.len() { return None; }
    let mut params = BTreeMap::new();
    for (expected, actual) in pattern.into_iter().zip(target) {
        if let Some(name) = expected.strip_prefix(':') {
            params.insert(name.to_string(), actual.to_string());
        } else if expected != actual {
            return None;
        }
    }
    Some(params)
}

fn __ax_loader_context(pattern: &str, request: &AxHttpRequest) -> AxRuntimeResult<AxLoaderContext> {
    let params = __ax_route_params(pattern, &request.target)
        .ok_or_else(|| AxRuntimeError::message("compiled route did not match request"))?;
    let mut context = AxLoaderContext::new();
    for (name, value) in params { context = context.with_param(name, value); }
    for (name, value) in request.query_fields() {
        context = context.with_query(name, value);
    }
    Ok(context)
}

"#,
    );

    out.push_str(&render_api_contract_context(plan));
    out.push_str("pub fn dispatch_api_route(runtime: &impl AxBackendRuntime, request: &AxHttpRequest, validate_responses: bool) -> AxRuntimeResult<Option<AxHttpResponse>> {\n");
    for handler in &plan.handlers {
        let AxHandlerKind::Route {
            method,
            path,
            returns,
            ..
        } = &handler.kind
        else {
            continue;
        };
        let validation = returns.as_ref().map_or_else(String::new, |contract| {
            if contract == "Binary" {
                return " if validate_responses { axonyx_runtime::validate_private_binary_response(&response).map_err(|_| AxRuntimeError::message(\"API Binary response validation failed\"))?; }".into();
            }
            format!(
                " if validate_responses {{ let body = response.body.chunks_iter().flat_map(|chunk| chunk.iter().copied()).collect::<Vec<_>>(); validate_api_response_bytes(response.status, &response.content_type, &body, {contract:?}, __ax_api_contract_context()).map_err(|error| AxRuntimeError::message(format!(\"API response validation failed for {method} {path}: {{error}}\")))?; }}"
            )
        });
        let binary_finalize = if returns.as_deref() == Some("Binary") {
            " let response = axonyx_runtime::finalize_private_binary_response(response);"
        } else {
            ""
        };
        let handler_suffix = if returns.as_deref() == Some("Binary") {
            ".unwrap_or_else(|_| axonyx_runtime::private_binary_failure())"
        } else {
            "?"
        };
        out.push_str(&format!(
            "    if request.method.eq_ignore_ascii_case({method:?}) && __ax_route_params({path:?}, &request.target).is_some() {{ let response = {}(runtime, request){handler_suffix};{binary_finalize}{validation} return Ok(Some(response)); }}\n",
            handler.rust_fn
        ));
    }
    out.push_str("    Ok(None)\n}\n\n");

    out.push_str("pub fn dispatch_action(runtime: &impl AxBackendRuntime, storage: &impl AxFileStorage, name: &str, request: &AxHttpRequest) -> AxRuntimeResult<Option<AxActionOutput>> {\n    match name {\n");
    for handler in &plan.handlers {
        let AxHandlerKind::Action { input, .. } = &handler.kind else {
            continue;
        };
        out.push_str(&format!("        {:?} => {{\n", handler.name));
        if input.is_empty() {
            out.push_str(&format!(
                "            {}(runtime, storage, request).map(Some)\n",
                handler.rust_fn
            ));
        } else {
            out.push_str(&format!(
                "            let input = {} {{\n",
                input_struct_name(&handler.rust_fn)
            ));
            for field in input {
                out.push_str(&format!(
                    "                {}: {},\n",
                    field.name,
                    render_route_input_field(field, &plan.types)
                ));
            }
            out.push_str("            };\n");
            out.push_str(&format!(
                "            {}(runtime, storage, request, &input).map(Some)\n",
                handler.rust_fn
            ));
        }
        out.push_str("        }\n");
    }
    out.push_str("        _ => Ok(None),\n    }\n}\n");

    out.push_str("\npub fn dispatch_loader(runtime: &impl AxBackendRuntime, name: &str, pattern: &str, request: &AxHttpRequest, args: &[Value]) -> AxRuntimeResult<Option<Value>> {\n    match name {\n");
    for handler in &plan.handlers {
        let AxHandlerKind::Loader { input, .. } = &handler.kind else {
            continue;
        };
        out.push_str(&format!("        {:?} => {{\n", handler.name));
        out.push_str("            let context = __ax_loader_context(pattern, request)?;\n");
        if ax_steps_use_auth_subject(plan.globals.iter().chain(handler.steps.iter())) {
            out.push_str("            let context = context.with_request(request);\n");
        }
        if input.is_empty() {
            out.push_str("            if !args.is_empty() { return Err(AxRuntimeError::message(\"compiled loader expected 0 arguments\")); }\n");
            out.push_str(&format!(
                "            {}(runtime, &context).map(Some)\n",
                handler.rust_fn
            ));
        } else {
            out.push_str(&format!(
                "            if args.len() > {} {{ return Err(AxRuntimeError::message(\"compiled loader received too many arguments\")); }}\n",
                input.len()
            ));
            out.push_str(&format!(
                "            let input = {} {{\n",
                input_struct_name(&handler.rust_fn)
            ));
            for (index, field) in input.iter().enumerate() {
                out.push_str(&format!(
                    "                {}: {},\n",
                    field.name,
                    render_loader_input_field(field, index)
                ));
            }
            out.push_str("            };\n");
            out.push_str(&format!(
                "            {}(runtime, &context, &input).map(Some)\n",
                handler.rust_fn
            ));
        }
        out.push_str("        }\n");
    }
    out.push_str("        _ => Ok(None),\n    }\n}\n");
    out
}

fn render_api_contract_context(plan: &AxBackendPlan) -> String {
    let mut expression = "AxDataContext::new()".to_string();
    for literal_union in &plan.literal_unions {
        let literals = literal_union
            .literals
            .iter()
            .map(|literal| format!("{literal:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        expression.push_str(&format!(
            ".with_literal_union({:?}, [{literals}])",
            literal_union.name
        ));
    }
    for record in &plan.types {
        let mut record_expression = format!("AxRecordType::new({:?})", record.name);
        for field in &record.fields {
            record_expression.push_str(&format!(
                ".field({:?}, {})",
                field.name,
                render_ax_type_expr(&field.ty)
            ));
        }
        expression.push_str(&format!(".with_record({record_expression})"));
    }
    format!(
        "fn __ax_api_contract_context() -> &'static AxDataContext {{\n    static CONTEXT: std::sync::OnceLock<AxDataContext> = std::sync::OnceLock::new();\n    CONTEXT.get_or_init(|| {expression})\n}}\n\n"
    )
}

fn render_ax_type_expr(ty: &AxType) -> String {
    match ty {
        AxType::String => "AxType::String".to_string(),
        AxType::Number => "AxType::Number".to_string(),
        AxType::Int => "AxType::Int".to_string(),
        AxType::Float => "AxType::Float".to_string(),
        AxType::Decimal => "AxType::Decimal".to_string(),
        AxType::Bool => "AxType::Bool".to_string(),
        AxType::DateTime => "AxType::DateTime".to_string(),
        AxType::Date => "AxType::Date".to_string(),
        AxType::Time => "AxType::Time".to_string(),
        AxType::Uuid => "AxType::Uuid".to_string(),
        AxType::Bytes => "AxType::Bytes".to_string(),
        AxType::File => "AxType::File".to_string(),
        AxType::FileRef => "AxType::FileRef".to_string(),
        AxType::Json => "AxType::Json".to_string(),
        AxType::Never => "AxType::Never".to_string(),
        AxType::Void => "AxType::Void".to_string(),
        AxType::List(item) => format!("AxType::list({})", render_ax_type_expr(item)),
        AxType::Map(key, value) => format!(
            "AxType::Map(Box::new({}), Box::new({}))",
            render_ax_type_expr(key),
            render_ax_type_expr(value)
        ),
        AxType::Set(item) => format!("AxType::Set(Box::new({}))", render_ax_type_expr(item)),
        AxType::Optional(item) => format!("AxType::optional({})", render_ax_type_expr(item)),
        AxType::Result(ok, error) => format!(
            "AxType::Result(Box::new({}), Box::new({}))",
            render_ax_type_expr(ok),
            render_ax_type_expr(error)
        ),
        AxType::Secret(item) => {
            format!("AxType::Secret(Box::new({}))", render_ax_type_expr(item))
        }
        AxType::Public(item) => {
            format!("AxType::Public(Box::new({}))", render_ax_type_expr(item))
        }
        AxType::Signal(item) => {
            format!("AxType::Signal(Box::new({}))", render_ax_type_expr(item))
        }
        AxType::Resource(value, error) => format!(
            "AxType::Resource(Box::new({}), Box::new({}))",
            render_ax_type_expr(value),
            render_ax_type_expr(error)
        ),
        AxType::Record(name) => format!("AxType::record({name:?})"),
        AxType::Unknown => "AxType::Unknown".to_string(),
    }
}

fn handler_input_fields(handler: &AxHandlerPlan) -> Option<&[AxFieldPlan]> {
    match &handler.kind {
        AxHandlerKind::Action { input, .. }
        | AxHandlerKind::Route { input, .. }
        | AxHandlerKind::Loader { input, .. }
            if !input.is_empty() =>
        {
            Some(input)
        }
        _ => None,
    }
}

fn render_route_input_binding(
    handler: &AxHandlerPlan,
    input: &[AxFieldPlan],
    records: &[AxRecordPlan],
) -> String {
    let mut out = format!(
        "    let input = {} {{\n",
        input_struct_name(&handler.rust_fn)
    );

    for field in input {
        out.push_str(&format!(
            "        {}: {},\n",
            field.name,
            render_route_input_field(field, records)
        ));
    }

    out.push_str("    };\n");
    out
}

fn render_route_input_field(field: &AxFieldPlan, records: &[AxRecordPlan]) -> String {
    if !field.optional
        && field.default.is_none()
        && records.iter().any(|record| record.name == field.rust_ty)
    {
        return format!(
            "serde_json::from_value::<{}>(axonyx_runtime::input::decode_record(Some(request), None, {:?}, {:?}, __ax_api_contract_context())?).map_err(|_| AxRuntimeError::invalid_input({:?}))?",
            field.rust_ty, field.name, field.rust_ty, field.name
        );
    }
    if field.rust_ty == "AxIncomingFile" {
        let missing_error = format!("missing required file input `{}`", field.name);
        return format!(
            "request.incoming_file({:?}).cloned().ok_or_else(|| AxRuntimeError::message({missing_error:?}))?",
            field.name
        );
    }
    let raw = format!("__ax_request_input_field(request, {:?})", field.name);
    render_input_field(field, &raw)
}

fn render_loader_input_field(field: &AxFieldPlan, index: usize) -> String {
    let raw = format!(
        "__ax_loader_input_field(request, args, {index}, {:?})",
        field.name
    );
    render_input_field(field, &raw)
}

fn render_input_field(field: &AxFieldPlan, raw: &str) -> String {
    let missing_error = format!("missing required input `{}`", field.name);

    if !field.optional && field.default.is_none() && field.rust_ty != "bool" {
        return match field.rust_ty.as_str() {
            "String" => format!("{raw}.ok_or_else(|| AxRuntimeError::invalid_input({:?}))?", field.name),
            "i64" | "u64" | "f64" => format!(
                "{raw}.ok_or_else(|| AxRuntimeError::invalid_input({:?}))?.trim().parse::<{}>().map_err(|_| AxRuntimeError::invalid_input({:?}))?",
                field.name,
                field.rust_ty,
                field.name
            ),
            "AxFileRef" => format!(
                "serde_json::from_str::<AxFileRef>(&{raw}.ok_or_else(|| AxRuntimeError::message({missing_error:?}))?).map_err(|_| AxRuntimeError::message({:?}))?",
                format!("input `{}` expected FileRef", field.name)
            ),
            _ => format!("{raw}.ok_or_else(|| AxRuntimeError::message({missing_error:?}))?"),
        };
    }

    let missing = if let Some(default) = &field.default {
        render_owned_expr(default)
    } else if field.optional {
        default_value_for_rust_type(&field.rust_ty)
    } else if field.rust_ty == "bool" {
        "false".to_string()
    } else {
        unreachable!("required non-bool fields return before fallback rendering");
    };

    match field.rust_ty.as_str() {
        "String" => format!("{raw}.unwrap_or_else(|| ({missing}).to_string())"),
        "bool" => format!(
            "{raw}.map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), \"true\" | \"1\" | \"on\" | \"yes\")).unwrap_or({missing})"
        ),
        "i64" | "u64" | "f64" => format!(
            "{raw}.map(|value| value.trim().parse::<{}>().map_err(|_| AxRuntimeError::invalid_input({:?}))).transpose()?.unwrap_or({missing})",
            field.rust_ty, field.name
        ),
        _ => format!("{raw}.unwrap_or_else(|| ({missing}).to_string())"),
    }
}

fn default_value_for_rust_type(rust_ty: &str) -> String {
    match rust_ty {
        "String" => "String::new()".to_string(),
        "bool" => "false".to_string(),
        "i64" | "u64" => "0".to_string(),
        "f64" => "0.0".to_string(),
        _ => "Default::default()".to_string(),
    }
}

fn render_step(
    step: &AxStepPlan,
    handler: &AxHandlerPlan,
    route_response: bool,
    action_response: bool,
    typed_bindings: &mut std::collections::BTreeMap<String, AxType>,
    context: &AxBackendRenderContext<'_>,
) -> Result<String, AxBackendCodegenError> {
    if let AxStepPlan::Return(AxReturnPlan::PublicResponse { args }) = step {
        let name = crate::ax_native::native_call_name(args)
            .ok_or(AxBackendCodegenError::InvalidPrivateResponse)?;
        let payload = render_native_payload(&args[1])?;
        return Ok(format!("    Ok(runtime.runtime_native_public_response(request, {name:?}, {payload}).unwrap_or_else(|_| axonyx_runtime::private_binary_failure()))\n"));
    }
    if let AxStepPlan::Return(AxReturnPlan::PrivateResponse { args }) = step {
        let name = crate::ax_native::native_call_name(args)
            .ok_or(AxBackendCodegenError::InvalidPrivateResponse)?;
        let payload = render_native_payload(&args[1])?;
        return Ok(format!("    Ok(runtime.runtime_native_private_response(request, {name:?}, {payload}).unwrap_or_else(|_| axonyx_runtime::private_binary_failure()))\n"));
    }
    if let AxStepPlan::Hook { phase, value } = step {
        if let Some(throttle) = parse_login_throttle_hook(&value.code)? {
            if !(route_response || action_response) || *phase != AxHookPhasePlan::Before {
                return Err(AxBackendCodegenError::InvalidLoginThrottleHook);
            }
            let limited = if action_response {
                "return Ok(AxActionOutput::new(__ax_action_error_payload(\"Too many requests.\".to_string(), json!({\"retryAfter\": seconds}), 429, __ax_redirect)).with_cookies(__ax_cookies));"
            } else {
                "let response = AxHttpResponse::json(429, &json!({\"error\":\"too many requests\"})).map_err(|_| AxRuntimeError::message(\"login throttle response failed\"))?.with_header(\"Retry-After\", seconds.to_string()).with_header(\"Cache-Control\", \"no-store\");\n                return Ok(__ax_finalize_response(response, __ax_headers, __ax_cookies));"
            };
            return Ok(format!(
                "    {{\n        static THROTTLE: std::sync::OnceLock<axonyx_runtime::login_throttle::AxLoginThrottle> = std::sync::OnceLock::new();\n        let throttle = THROTTLE.get_or_init(|| axonyx_runtime::login_throttle::AxLoginThrottle::new({}, std::time::Duration::from_secs({}), 4096).expect(\"validated login throttle configuration\"));\n        let key = json!({});\n        match throttle.try_acquire(key.as_str().ok_or_else(|| AxRuntimeError::message(\"login throttle key must be String\"))?) {{\n            Ok(()) => {{}},\n            Err(axonyx_runtime::login_throttle::AxLoginThrottleError::Limited {{ retry_after }}) => {{\n                let seconds = (retry_after.as_secs() + u64::from(retry_after.subsec_nanos() != 0)).max(1);\n                {limited}\n            }},\n            Err(_) => return Err(AxRuntimeError::message(\"login throttle unavailable\")),\n        }}\n    }}\n",
                throttle.attempts, throttle.seconds, render_borrowed_expr(&throttle.key)
            ));
        }
    }
    let output = match step {
        AxStepPlan::Let { binding, value } => {
            let rendered = render_value_plan(
                value,
                handler,
                context,
                typed_bindings,
            )?;
            if let Some(ty) = query_call_return_type(value, context.handlers)? {
                let rust_ty = rust_function_return_type(&ty, binding)?;
                typed_bindings.insert(binding.clone(), ty);
                format!(
                    "    let {binding}: {rust_ty} = serde_json::from_value({rendered}).map_err(|error| AxRuntimeError::message(format!(\"data binding `{binding}` failed `{rust_ty}` decoding: {{error}}\")))?;\n"
                )
            } else {
                format!("    let {binding} = {rendered};\n")
            }
        }
        AxStepPlan::Transaction { operations } => {
            let rendered = operations
                .iter()
                .map(render_transaction_operation)
                .collect::<Vec<_>>()
                .join(",\n");
            let mut output = format!(
                "    runtime.transaction(&AxTransactionRequest {{\n        operations: vec![\n{rendered}\n        ],\n    }})?;\n"
            );
            if action_response {
                for resource in operations.iter().map(transaction_operation_resource) {
                    output.push_str(&format!(
                        "    __ax_push_invalidation(&mut __ax_invalidations, {:?}.to_string(), false);\n",
                        resource
                    ));
                }
            }
            output
        }
        AxStepPlan::Insert { collection, fields } => {
            let invalidation = if action_response {
                format!(
                    "    __ax_push_invalidation(&mut __ax_invalidations, {:?}.to_string(), false);\n",
                    collection
                )
            } else {
                String::new()
            };
            format!(
                "    runtime.insert(&AxInsertRequest {{\n        collection: {:?}.to_string(),\n        fields: {},\n    }})?;\n{invalidation}",
                collection,
                render_fields_map(fields)
            )
        }
        AxStepPlan::Update {
            collection,
            fields,
            filters,
        } => {
            let invalidation = if action_response {
                format!(
                    "    __ax_push_invalidation(&mut __ax_invalidations, {:?}.to_string(), false);\n",
                    collection
                )
            } else {
                String::new()
            };
            format!(
                "    runtime.update(&AxUpdateRequest {{\n        collection: {:?}.to_string(),\n        fields: {},\n        filters: {},\n    }})?;\n{invalidation}",
                collection,
                render_fields_map(fields),
                render_query_filters(filters)
            )
        }
        AxStepPlan::Delete { collection, filters } => {
            let invalidation = if action_response {
                format!(
                    "    __ax_push_invalidation(&mut __ax_invalidations, {:?}.to_string(), false);\n",
                    collection
                )
            } else {
                String::new()
            };
            format!(
                "    runtime.delete(&AxDeleteRequest {{\n        collection: {:?}.to_string(),\n        filters: {},\n    }})?;\n{invalidation}",
                collection,
                render_query_filters(filters)
            )
        }
        AxStepPlan::Revalidate { target, literal } => {
            let target = if *literal {
                render_literal_revalidation_target(target)
            } else {
                render_borrowed_expr(target)
            };
            if action_response {
                format!(
                    "    let __ax_revalidate_target = ({target}).to_string();\n    runtime.revalidate(&__ax_revalidate_target)?;\n    if __ax_revalidate_target.starts_with('/') {{ __ax_redirect = Some(__ax_revalidate_target.clone()); }}\n    __ax_push_invalidation(&mut __ax_invalidations, __ax_revalidate_target, true);\n"
                )
            } else {
                format!("    runtime.revalidate({target})?;\n")
            }
        }
        AxStepPlan::Patch { signal, value } => {
            if action_response {
                format!(
                    "    __ax_patches.push(json!({{\"op\":\"set\",\"signal\":{},\"value\":{},\"source\":\"action\"}}));\n",
                    render_string_expr(signal),
                    render_borrowed_expr(value)
                )
            } else {
                format!("    // patch {} = {}\n", signal.code, value.code)
            }
        }
        AxStepPlan::Hook { phase, value } if route_response => {
            render_route_hook_step(*phase, value)
        }
        AxStepPlan::Hook { phase, value } => {
            let phase = match phase {
                AxHookPhasePlan::Before => "before",
                AxHookPhasePlan::After => "after",
            };
            format!("    // {phase} hook {}\n", value.code)
        }
        AxStepPlan::Header { name, value } if route_response => format!(
            "    __ax_headers.insert({}, {});\n",
            render_string_expr(name),
            render_string_expr(value)
        ),
        AxStepPlan::Header { name, value } => {
            format!("    // header {} = {}\n", name.code, value.code)
        }
        AxStepPlan::Cookie { name, value } if route_response || action_response => format!(
            "    __ax_cookies.push(AxCookie::new({}, {}).with_path(\"/\"));\n",
            render_string_expr(name),
            render_string_expr(value)
        ),
        AxStepPlan::Cookie { name, value } => {
            format!("    // cookie {} = {}\n", name.code, value.code)
        }
        AxStepPlan::ClearCookie { name } if route_response || action_response => format!(
            "    __ax_cookies.push(AxCookie::new({}, \"\").with_path(\"/\").with_max_age(0));\n",
            render_string_expr(name)
        ),
        AxStepPlan::ClearCookie { name } => format!("    // clearCookie {}\n", name.code),
        AxStepPlan::SessionCreate { subject, data } => format!(
            "    let __ax_session_data: BTreeMap<String, Value> = serde_json::from_value(json!({})).map_err(|_| AxRuntimeError::message(\"Session.create data must be an object\"))?;\n    let __ax_session_subject = json!({});\n    let (_, __ax_session_cookie) = runtime.create_session(__ax_session_subject.as_str().ok_or_else(|| AxRuntimeError::message(\"Session.create subject must be String\"))?, __ax_session_data)?;\n    __ax_cookies.push(__ax_session_cookie);\n",
            render_borrowed_expr(data),
            render_borrowed_expr(subject)
        ),
        AxStepPlan::SessionDestroy => {
            "    __ax_cookies.push(runtime.destroy_session(request)?);\n".to_string()
        }
        AxStepPlan::SessionRefresh => "    let (_, __ax_session_cookie) = runtime.refresh_session(request)?.ok_or_else(|| AxRuntimeError::message(\"Session.refresh requires an active session\"))?;\n    __ax_cookies.push(__ax_session_cookie);\n".to_string(),
        AxStepPlan::Require { value, fallback } if route_response => {
            let mut rendered = format!(
                "    if !__ax_truthy(&json!({})) {{\n{}    }}\n",
                render_borrowed_expr(value),
                render_require_fallback(fallback.as_ref())
            );
            rendered.push_str(&render_optional_binding_narrowing(value, typed_bindings));
            rendered
        }
        AxStepPlan::Require { value, fallback } if action_response => {
            let mut rendered = format!(
                "    if !__ax_truthy(&json!({})) {{\n{}    }}\n",
                render_borrowed_expr(value),
                render_action_require_fallback(fallback.as_ref())
            );
            rendered.push_str(&render_optional_binding_narrowing(value, typed_bindings));
            rendered
        }
        AxStepPlan::Require { value, fallback } => {
            let error = match fallback.as_ref() {
                Some(AxReturnPlan::Redirect { target, status }) => format!(
                    "AxRuntimeError::page_redirect({}, {})",
                    render_owned_expr(target),
                    status.unwrap_or(302)
                ),
                Some(AxReturnPlan::NotFound) => "AxRuntimeError::NotFound".to_string(),
                Some(AxReturnPlan::Forbidden) => "AxRuntimeError::Forbidden".to_string(),
                Some(AxReturnPlan::Expr(expr)) | Some(AxReturnPlan::Json(expr))
                    if render_error_call_message(expr).is_some() => "AxRuntimeError::Unauthorized".to_string(),
                _ => "AxRuntimeError::message(\"Backend requirement was not satisfied\")".to_string(),
            };
            let mut rendered = format!(
                "    if !__ax_truthy(&json!({})) {{\n        return Err({error});\n    }}\n",
                render_borrowed_expr(value)
            );
            rendered.push_str(&render_optional_binding_narrowing(value, typed_bindings));
            rendered
        }
        AxStepPlan::Return(value) => render_return_step(value, route_response, action_response),
        AxStepPlan::Send { target, payload } => format!(
            "    runtime.send(&AxSendRequest {{\n        target: {:?}.to_string(),\n        payload: json!({}),\n    }})?;\n",
            target,
            render_borrowed_expr(payload)
        ),
    };
    Ok(output)
}

pub struct AxLoginThrottleHook {
    pub key: AxRustExpr,
    pub attempts: u32,
    pub seconds: u64,
}

pub fn validate_login_throttle_hooks(handler: &AxHandlerPlan) -> Result<(), AxBackendCodegenError> {
    let mut seen = std::collections::BTreeSet::new();
    for (index, step) in handler.steps.iter().enumerate() {
        if let AxStepPlan::Hook { phase, value } = step {
            if parse_login_throttle_hook(&value.code)?.is_some()
                && (*phase != AxHookPhasePlan::Before
                    || !matches!(
                        handler.kind,
                        AxHandlerKind::Route { .. } | AxHandlerKind::Action { .. }
                    )
                    || !seen.insert(&value.code)
                    || handler.steps[..index].iter().any(|step| {
                        !matches!(
                            step,
                            AxStepPlan::Hook {
                                phase: AxHookPhasePlan::Before,
                                ..
                            }
                        )
                    }))
            {
                return Err(AxBackendCodegenError::InvalidLoginThrottleHook);
            }
        }
    }
    Ok(())
}

pub fn parse_login_throttle_hook(
    code: &str,
) -> Result<Option<AxLoginThrottleHook>, AxBackendCodegenError> {
    let code = code.trim();
    if code.starts_with("Login.throttle") {
        return Err(AxBackendCodegenError::InvalidLoginThrottleHook);
    }
    if !code.starts_with("Login::throttle") {
        return Ok(None);
    }
    let invalid = || AxBackendCodegenError::InvalidLoginThrottleHook;
    let inner = code
        .strip_prefix("Login::throttle(")
        .and_then(|code| code.strip_suffix(')'))
        .ok_or_else(invalid)?;
    let (key, rest) = split_codegen_binary_args(inner).ok_or_else(invalid)?;
    let (attempts, seconds) = split_codegen_binary_args(rest).ok_or_else(invalid)?;
    let attempts = attempts.trim().parse::<u32>().map_err(|_| invalid())?;
    let seconds = seconds.trim().parse::<u64>().map_err(|_| invalid())?;
    if key.trim().is_empty() || !(1..=1000).contains(&attempts) || !(1..=86400).contains(&seconds) {
        return Err(invalid());
    }
    Ok(Some(AxLoginThrottleHook {
        key: AxRustExpr::new(key.trim()),
        attempts,
        seconds,
    }))
}

fn query_call_return_type(
    value: &AxValuePlan,
    handlers: &[AxHandlerPlan],
) -> Result<Option<AxType>, AxBackendCodegenError> {
    let AxValuePlan::Call { path, .. } = value else {
        return Ok(None);
    };
    let [name] = path.as_slice() else {
        return Ok(None);
    };
    let Some(query) = handlers.iter().find(|handler| {
        handler.name == *name && matches!(handler.kind, AxHandlerKind::Loader { .. })
    }) else {
        return Ok(None);
    };
    let AxHandlerKind::Loader { returns, .. } = &query.kind else {
        unreachable!("query lookup only returns loader handlers");
    };
    let Some(returns) = returns else {
        return Ok(None);
    };
    AxType::parse_annotation(returns).map(Some).map_err(|_| {
        AxBackendCodegenError::InvalidFunctionReturnType {
            function: query.name.clone(),
            ty: returns.clone(),
        }
    })
}

fn render_optional_binding_narrowing(
    value: &AxRustExpr,
    typed_bindings: &mut std::collections::BTreeMap<String, AxType>,
) -> String {
    let binding = value.code.trim();
    if !is_rust_identifier(binding) {
        return String::new();
    }
    let Some(AxType::Optional(inner)) = typed_bindings.get(binding).cloned() else {
        return String::new();
    };
    typed_bindings.insert(binding.to_string(), inner.as_ref().clone());
    format!(
        "    let {binding} = match {binding} {{ Some(value) => value, None => unreachable!(\"Axonyx require guard returned for an empty optional binding\") }};\n"
    )
}

fn is_rust_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

fn render_transaction_operation(operation: &AxTransactionOperationPlan) -> String {
    match operation {
        AxTransactionOperationPlan::Insert { collection, fields } => format!(
            "            AxTransactionOperation::Insert(AxInsertRequest {{ collection: {:?}.to_string(), fields: {} }})",
            collection,
            render_fields_map(fields)
        ),
        AxTransactionOperationPlan::Update {
            collection,
            fields,
            filters,
        } => format!(
            "            AxTransactionOperation::Update(AxUpdateRequest {{ collection: {:?}.to_string(), fields: {}, filters: {} }})",
            collection,
            render_fields_map(fields),
            render_query_filters(filters)
        ),
        AxTransactionOperationPlan::Delete {
            collection,
            filters,
        } => format!(
            "            AxTransactionOperation::Delete(AxDeleteRequest {{ collection: {:?}.to_string(), filters: {} }})",
            collection,
            render_query_filters(filters)
        ),
    }
}

fn transaction_operation_resource(operation: &AxTransactionOperationPlan) -> &str {
    match operation {
        AxTransactionOperationPlan::Insert { collection, .. }
        | AxTransactionOperationPlan::Update { collection, .. }
        | AxTransactionOperationPlan::Delete { collection, .. } => collection,
    }
}

fn render_route_hook_step(phase: AxHookPhasePlan, value: &AxRustExpr) -> String {
    match value.code.as_str() {
        "Security.headers" => {
            "    __ax_headers.insert(\"X-Content-Type-Options\".to_string(), \"nosniff\".to_string());\n    __ax_headers.insert(\"Referrer-Policy\".to_string(), \"strict-origin-when-cross-origin\".to_string());\n".to_string()
        }
        "Cache.noStore" => {
            "    __ax_headers.insert(\"Cache-Control\".to_string(), \"no-store\".to_string());\n"
                .to_string()
        }
        "Auth.session" | "Auth.bearer" | "Auth.signedSession" | "Auth.subject" => format!(
            "    if {}.is_empty() {{\n{}    }}\n",
            render_string_expr(value),
            render_require_fallback(None)
        ),
        _ => {
            let phase = match phase {
                AxHookPhasePlan::Before => "before",
                AxHookPhasePlan::After => "after",
            };
            format!("    // {phase} hook {}\n", value.code)
        }
    }
}

fn render_value_plan(
    value: &AxValuePlan,
    handler: &AxHandlerPlan,
    context: &AxBackendRenderContext<'_>,
    typed_bindings: &std::collections::BTreeMap<String, AxType>,
) -> Result<String, AxBackendCodegenError> {
    let output = match value {
        AxValuePlan::Expr(expr) => format!("json!({})", render_borrowed_expr(expr)),
        AxValuePlan::Call { path, args } => {
            if path == &["Native", "privateResponse"] {
                return Err(AxBackendCodegenError::InvalidPrivateResponse);
            }
            if path == &["Native", "publicResponse"] {
                return Err(AxBackendCodegenError::InvalidPrivateResponse);
            }
            if path == &["Native", "call"] {
                let name = crate::ax_native::native_call_name(args)
                    .ok_or(AxBackendCodegenError::InvalidNativeCall)?;
                return Ok(format!(
                    "runtime.runtime_native_call({name:?}, {})?",
                    render_native_payload(&args[1])?
                ));
            }
            if path == &["Uuid", "new"] {
                if !args.is_empty()
                    || !matches!(
                        handler.kind,
                        AxHandlerKind::Action { .. } | AxHandlerKind::Route { .. }
                    )
                {
                    return Err(AxBackendCodegenError::InvalidUuidNewCall);
                }
                return Ok("json!(axonyx_runtime::new_uuid())".to_string());
            }
            if path == &["Password", "hash"] {
                if !matches!(
                    handler.kind,
                    AxHandlerKind::Action { .. } | AxHandlerKind::Route { .. }
                ) {
                    return Err(AxBackendCodegenError::PasswordHashOutsideRequestHandler {
                        handler: handler.name.clone(),
                    });
                }
                let [password] = args.as_slice() else {
                    return Err(AxBackendCodegenError::InvalidPasswordHashArguments);
                };
                return Ok(format!(
                    "{{ let __ax_password = json!({}); json!(axonyx_runtime::password::AxPassword::hash(__ax_password.as_str().ok_or_else(|| AxRuntimeError::message(\"Password.hash requires String argument\"))?).map_err(|_| AxRuntimeError::message(\"password hashing failed\"))?) }}",
                    render_borrowed_expr(password)
                ));
            }
            if path == &["Password", "verifyOptional"] {
                if !matches!(
                    handler.kind,
                    AxHandlerKind::Action { .. } | AxHandlerKind::Route { .. }
                ) {
                    return Err(AxBackendCodegenError::PasswordVerifyOutsideRequestHandler {
                        handler: handler.name.clone(),
                    });
                }
                let invalid = || AxBackendCodegenError::InvalidOptionalPasswordVerifyArguments;
                let [password, hash] = args.as_slice() else {
                    return Err(invalid());
                };
                let (binding, field) = hash.code.split_once("?.").ok_or_else(invalid)?;
                let Some(AxType::Optional(inner)) = typed_bindings.get(binding) else {
                    return Err(invalid());
                };
                let AxType::Record(record) = inner.as_ref() else {
                    return Err(invalid());
                };
                if !context.records.iter().any(|item| {
                    item.name == *record
                        && item
                            .fields
                            .iter()
                            .any(|item| item.name == field && item.ty == AxType::String)
                }) {
                    return Err(invalid());
                }
                return Ok(format!("{{ let __ax_password = json!({}); json!(axonyx_runtime::password::AxPassword::verify_optional(__ax_password.as_str().ok_or_else(|| AxRuntimeError::message(\"Password.verifyOptional requires String password\"))?, {binding}.as_ref().map(|record| record.{field}.as_str())).map_err(|_| AxRuntimeError::message(\"password verification failed\"))?) }}", render_borrowed_expr(password)));
            }
            if path == &["Password", "verify"] {
                if !matches!(
                    handler.kind,
                    AxHandlerKind::Action { .. } | AxHandlerKind::Route { .. }
                ) {
                    return Err(AxBackendCodegenError::PasswordVerifyOutsideRequestHandler {
                        handler: handler.name.clone(),
                    });
                }
                let [password, hash] = args.as_slice() else {
                    return Err(AxBackendCodegenError::InvalidPasswordVerifyArguments);
                };
                return Ok(format!(
                    "{{ let __ax_password = json!({}); let __ax_hash = json!({}); json!(axonyx_runtime::password::AxPassword::verify(__ax_password.as_str().ok_or_else(|| AxRuntimeError::message(\"Password.verify requires String arguments\"))?, __ax_hash.as_str().ok_or_else(|| AxRuntimeError::message(\"Password.verify requires String arguments\"))?).map_err(|_| AxRuntimeError::message(\"password verification failed\"))?) }}",
                    render_borrowed_expr(password), render_borrowed_expr(hash)
                ));
            }
            let query = path.first().filter(|_| path.len() == 1).and_then(|name| {
                context.handlers.iter().find(|candidate| {
                    candidate.name == *name
                        && matches!(candidate.kind, AxHandlerKind::Loader { .. })
                })
            });
            if let Some(query) = query {
                let pattern = match &handler.kind {
                    AxHandlerKind::Route { path, .. } => format!("{path:?}"),
                    // Action queries have transport request context, not caller-supplied page params.
                    AxHandlerKind::Action { .. } => {
                        "__ax_request_path(&request.target)".to_string()
                    }
                    AxHandlerKind::Loader { .. } | AxHandlerKind::Job => {
                        return Err(AxBackendCodegenError::QueryCallOutsideRequestHandler {
                            query: query.name.clone(),
                            handler: handler.name.clone(),
                        });
                    }
                };
                let args = args
                    .iter()
                    .map(|arg| format!("json!({})", render_borrowed_expr(arg)))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "dispatch_loader(runtime, {:?}, {pattern}, request, &[{args}])?.ok_or_else(|| AxRuntimeError::message({:?}))?",
                    query.name,
                    format!("compiled query function `{}` was not registered", query.name)
                )
            } else {
                format!("json!(&{})", render_call_expr(path, args))
            }
        }
        AxValuePlan::StorageSave { capability, input } => {
            format!("json!(storage.save_file({capability:?}, &input.{input})?)")
        }
        AxValuePlan::Query(query) => match &query.source {
            AxQuerySourcePlan::RawSql { .. } => {
                format!("runtime.query(&{})?", render_raw_sql_query_plan(query))
            }
            _ => format!("runtime.load(&{})?", render_query_plan(query)),
        },
    };
    Ok(output)
}

fn render_call_expr(path: &[String], args: &[AxRustExpr]) -> String {
    if path == ["list"] {
        let args = args
            .iter()
            .map(render_owned_expr)
            .collect::<Vec<_>>()
            .join(", ");
        return format!("vec![{args}]");
    }
    let target = path.join("::");
    let args = args
        .iter()
        .map(render_owned_expr)
        .collect::<Vec<_>>()
        .join(", ");
    format!("{target}({args})")
}

fn render_query_plan(query: &AxQueryPlan) -> String {
    let joins = if query.joins.is_empty() {
        "vec![]".to_string()
    } else {
        let entries = query
            .joins
            .iter()
            .map(|join| {
                let columns = join
                    .columns
                    .iter()
                    .map(|column| {
                        format!(
                            "AxQueryJoinColumnRequest {{ source: {:?}.to_string(), target: {:?}.to_string() }}",
                            column.source, column.target
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "AxQueryJoinRequest {{ collection: {:?}.to_string(), columns: vec![{columns}] }}",
                    join.collection
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!("vec![{entries}]")
    };
    let filters = if query.filters.is_empty() {
        "vec![]".to_string()
    } else {
        let entries = query
            .filters
            .iter()
            .map(|filter| {
                format!(
                    "AxQueryFilterRequest {{ field: {:?}.to_string(), op: {}, value: json!({}) }}",
                    filter.field,
                    render_filter_op(filter.op),
                    render_borrowed_expr(&filter.value)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!("vec![{entries}]")
    };

    let orders = if query.orders.is_empty() {
        "vec![]".to_string()
    } else {
        let entries = query
            .orders
            .iter()
            .map(|order| {
                format!(
                    "AxQueryOrderRequest {{ field: {:?}.to_string(), direction: {} }}",
                    order.field,
                    render_order_direction(order.direction)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!("vec![{entries}]")
    };

    let source = match &query.source {
        AxQuerySourcePlan::Stream { collection } => format!("{collection:?}.to_string()"),
        AxQuerySourcePlan::ContentCollection { collection } => {
            format!("{collection:?}.to_string()")
        }
        AxQuerySourcePlan::RawSql { .. } => {
            unreachable!("raw sql queries are rendered by render_raw_sql_query_plan")
        }
    };

    format!(
        "AxQueryRequest {{ collection: {source}, joins: {joins}, filters: {filters}, orders: {orders}, limit: {}, offset: {}, mode: {} }}",
        render_option_u32(query.limit),
        render_option_u32(query.offset),
        render_query_mode(query.mode)
    )
}

fn render_query_mode(mode: AxQueryModePlan) -> &'static str {
    match mode {
        AxQueryModePlan::Many => "AxQueryMode::Many",
        AxQueryModePlan::First => "AxQueryMode::First",
    }
}

fn render_raw_sql_query_plan(query: &AxQueryPlan) -> String {
    let AxQuerySourcePlan::RawSql { sql, params } = &query.source else {
        unreachable!("raw sql renderer requires raw sql source");
    };

    let params = if params.is_empty() {
        "vec![]".to_string()
    } else {
        let entries = params
            .iter()
            .map(|param| format!("json!({})", render_borrowed_expr(param)))
            .collect::<Vec<_>>()
            .join(", ");
        format!("vec![{entries}]")
    };

    format!(
        "AxRawSqlRequest {{ sql: {:?}.to_string(), params: {params} }}",
        sql
    )
}

fn render_fields_map(fields: &[AxAssignmentPlan]) -> String {
    if fields.is_empty() {
        return "BTreeMap::new()".to_string();
    }

    let entries = fields
        .iter()
        .map(|field| {
            format!(
                "({:?}.to_string(), json!({}))",
                field.name,
                render_borrowed_expr(&field.value)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");

    format!("BTreeMap::from([{entries}])")
}

fn render_query_filters(filters: &[AxQueryFilterPlan]) -> String {
    if filters.is_empty() {
        return "Vec::new()".to_string();
    }

    let entries = filters
        .iter()
        .map(|filter| {
            format!(
                "AxQueryFilterRequest {{ field: {:?}.to_string(), op: {}, value: json!({}) }}",
                filter.field,
                render_filter_op(filter.op),
                render_borrowed_expr(&filter.value)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");

    format!("vec![{entries}]")
}

fn render_borrowed_expr(expr: &AxRustExpr) -> String {
    if let Some(context_expr) = render_context_lookup(&expr.code) {
        context_expr
    } else {
        format!("&{}", render_codegen_expr(&expr.code))
    }
}

// Lowered object/list literals need each leaf resolved against request context.
// Wrapping the entire literal in json! leaves query/form members as Rust fields.
fn render_native_payload(expr: &AxRustExpr) -> Result<String, AxBackendCodegenError> {
    let code = expr.code.trim();
    if let Some(fields) = code
        .strip_prefix("json!({")
        .and_then(|code| code.strip_suffix("})"))
    {
        if fields.trim().is_empty() {
            return Ok("json!({})".into());
        }
        let fields = split_codegen_args(fields)
            .into_iter()
            .map(|field| {
                let mut key = serde_json::Deserializer::from_str(field).into_iter::<String>();
                let name = key
                    .next()
                    .and_then(Result::ok)
                    .ok_or(AxBackendCodegenError::InvalidNativeCall)?;
                let value = field[key.byte_offset()..]
                    .trim()
                    .strip_prefix(':')
                    .ok_or(AxBackendCodegenError::InvalidNativeCall)?;
                Ok(format!(
                    "{name:?}: {}",
                    render_native_payload(&AxRustExpr::new(value.trim()))?
                ))
            })
            .collect::<Result<Vec<_>, AxBackendCodegenError>>()?;
        return Ok(format!("json!({{{}}})", fields.join(", ")));
    }
    if let Some(items) = code
        .strip_prefix("vec![")
        .and_then(|code| code.strip_suffix(']'))
    {
        if items.trim().is_empty() {
            return Ok("json!([])".into());
        }
        let items = split_codegen_args(items)
            .into_iter()
            .map(|item| render_native_payload(&AxRustExpr::new(item)))
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(format!("json!([{}])", items.join(", ")));
    }
    Ok(format!("json!({})", render_borrowed_expr(expr)))
}

fn render_literal_revalidation_target(expr: &AxRustExpr) -> String {
    let target = expr
        .code
        .trim()
        .trim_end_matches(".to_string()")
        .trim()
        .trim_matches('"')
        .to_string();
    format!("{target:?}")
}

fn render_owned_expr(expr: &AxRustExpr) -> String {
    render_context_lookup(&expr.code)
        .map(|value| value.trim_start_matches('&').to_string())
        .unwrap_or_else(|| render_codegen_expr(&expr.code))
}

fn render_codegen_expr(code: &str) -> String {
    let code = render_context_members(code);
    render_codegen_intrinsics(&code)
}

fn render_codegen_intrinsics(code: &str) -> String {
    let code = code.trim();
    for name in ["Login.accountKey", "Login::accountKey"] {
        if let Some(inner) = code
            .strip_prefix(&format!("{name}("))
            .and_then(|value| value.strip_suffix(')'))
        {
            let args = split_codegen_args(inner);
            if let [email] = args.as_slice() {
                return format!(
                    "axonyx_runtime::login_throttle::account_key(&({}))",
                    render_codegen_expr(email)
                );
            }
        }
    }
    for (name, predicate) in [
        ("Validate.email", "email"),
        ("Validate.password", "password"),
        ("Validate::email", "email"),
        ("Validate::password", "password"),
    ] {
        if let Some(inner) = code
            .strip_prefix(&format!("{name}("))
            .and_then(|value| value.strip_suffix(')'))
        {
            let args = split_codegen_args(inner);
            if let [arg] = args.as_slice() {
                return format!(
                    "axonyx_runtime::validation::{predicate}(&({}))",
                    render_codegen_expr(arg)
                );
            }
        }
    }
    let Some(inner) = code
        .strip_prefix("contains(")
        .and_then(|value| value.strip_suffix(')'))
    else {
        return code.to_string();
    };
    let Some((items, value)) = split_codegen_binary_args(inner) else {
        return code.to_string();
    };
    let items = render_codegen_expr(items);
    // Literal lists must not require a Rust element type for an empty vec![].
    let options = match items
        .strip_prefix("vec![")
        .and_then(|items| items.strip_suffix(']'))
    {
        Some(items) => format!("serde_json::json!([{items}])"),
        None => format!("serde_json::json!({items})"),
    };
    format!(
        "match ({options}).as_array() {{ Some(__ax_items) => __ax_items.contains(&serde_json::json!({})), None => false }}",
        render_codegen_expr(value)
    )
}

const BACKEND_OPTIONAL_JSON_HELPER: &str = r#"
struct __AxJsonOptional(Option<Value>);

impl __AxJsonOptional {
    fn unwrap_or<T: axonyx_runtime::serde::Serialize>(self, fallback: T) -> Value {
        self.0.unwrap_or_else(|| json!(fallback))
    }
}

impl axonyx_runtime::serde::Serialize for __AxJsonOptional {
    fn serialize<S: axonyx_runtime::serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

fn __ax_json_optional_member(value: &Value, field: &str) -> __AxJsonOptional {
    __AxJsonOptional(value.get(field).filter(|field| !field.is_null()).cloned())
}

"#;

const BACKEND_LENGTH_HELPER: &str = r#"
fn __ax_is_null(value: &impl axonyx_runtime::serde::Serialize) -> Result<bool, AxRuntimeError> {
    serde_json::to_value(value).map(|value| value.is_null())
        .map_err(|_| AxRuntimeError::message("null predicate value cannot be serialized"))
}
fn __ax_length(value: &impl axonyx_runtime::serde::Serialize) -> Result<i64, AxRuntimeError> {
    let value = serde_json::to_value(value)
        .map_err(|_| AxRuntimeError::message("length value cannot be serialized"))?;
    let length = match &value {
        Value::String(value) => value.encode_utf16().count(),
        Value::Array(value) => value.len(),
        _ => return Err(AxRuntimeError::message("length expects String or List")),
    };
    i64::try_from(length).map_err(|_| AxRuntimeError::message("length exceeds Int range"))
}
"#;

// Borrow operands so a concatenation does not consume reusable handler inputs.
const BACKEND_ADDITION_HELPER: &str = r#"
trait __AxAdd<Rhs> {
    type Output;
    fn ax_add(&self, rhs: &Rhs) -> Self::Output;
}
fn __ax_add<L, R>(left: &L, right: &R) -> L::Output
where L: __AxAdd<R> {
    left.ax_add(right)
}
impl __AxAdd<String> for String {
    type Output = String;
    fn ax_add(&self, rhs: &String) -> String {
        let mut result = self.clone();
        result.push_str(rhs);
        result
    }
}
macro_rules! __ax_numeric_add {
    ($($ty:ty),*) => {$(
        impl __AxAdd<$ty> for $ty {
            type Output = $ty;
            fn ax_add(&self, rhs: &$ty) -> $ty {
                self.checked_add(*rhs).expect("integer addition overflow")
            }
        }
    )*};
}
__ax_numeric_add!(i32, i64, u64);
fn __ax_finite_add(left: f64, right: f64) -> f64 {
    let result = left + right;
    assert!(result.is_finite(), "non-finite addition result");
    result
}
impl __AxAdd<f64> for f64 {
    type Output = f64;
    fn ax_add(&self, rhs: &f64) -> f64 { __ax_finite_add(*self, *rhs) }
}
macro_rules! __ax_string_scalar_add {
    ($($ty:ty),*) => {$(
        impl __AxAdd<$ty> for String {
            type Output = String;
            fn ax_add(&self, rhs: &$ty) -> String { format!("{}{}", self, rhs) }
        }
        impl __AxAdd<String> for $ty {
            type Output = String;
            fn ax_add(&self, rhs: &String) -> String { format!("{}{}", self, rhs) }
        }
    )*};
}
__ax_string_scalar_add!(i32, i64, u64, bool);
impl __AxAdd<f64> for String {
    type Output = String;
    fn ax_add(&self, rhs: &f64) -> String {
        assert!(rhs.is_finite(), "non-finite String operand");
        format!("{}{}", self, if *rhs == 0.0 { 0.0 } else { *rhs })
    }
}
impl __AxAdd<String> for f64 {
    type Output = String;
    fn ax_add(&self, rhs: &String) -> String {
        assert!(self.is_finite(), "non-finite String operand");
        format!("{}{}", if *self == 0.0 { 0.0 } else { *self }, rhs)
    }
}
macro_rules! __ax_float_add {
    ($($ty:ty),*) => {$(
        impl __AxAdd<f64> for $ty {
            type Output = f64;
            fn ax_add(&self, rhs: &f64) -> f64 { __ax_finite_add(*self as f64, *rhs) }
        }
        impl __AxAdd<$ty> for f64 {
            type Output = f64;
            fn ax_add(&self, rhs: &$ty) -> f64 { __ax_finite_add(*self, *rhs as f64) }
        }
    )*};
}
__ax_float_add!(i32, i64, u64);
impl __AxAdd<i32> for i64 {
    type Output = i64;
    fn ax_add(&self, rhs: &i32) -> i64 { self.checked_add(i64::from(*rhs)).expect("integer addition overflow") }
}
impl __AxAdd<i64> for i32 {
    type Output = i64;
    fn ax_add(&self, rhs: &i64) -> i64 { i64::from(*self).checked_add(*rhs).expect("integer addition overflow") }
}

"#;

fn split_codegen_binary_args(input: &str) -> Option<(&str, &str)> {
    let args = split_codegen_args(input);
    if args.len() < 2 {
        return None;
    }
    let left = args[0];
    let right = input
        .trim_start()
        .strip_prefix(left)?
        .trim_start()
        .strip_prefix(',')?
        .trim();
    (!left.is_empty() && !right.is_empty()).then_some((left, right))
}

fn split_codegen_args(input: &str) -> Vec<&str> {
    let mut args = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for (index, ch) in input.char_indices() {
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == active {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                args.push(input[start..index].trim());
                start = index + ch.len_utf8();
            }
            _ => {}
        }
    }
    args.push(input[start..].trim());
    args
}

fn render_string_expr(expr: &AxRustExpr) -> String {
    format!("({}).to_string()", render_owned_expr(expr))
}

fn render_redirect_target(expr: &AxRustExpr) -> String {
    // Native bindings hold JSON Values; Value::to_string would quote a URL.
    format!(
        "json!({}).as_str().ok_or_else(|| AxRuntimeError::message(\"Redirect target must be a string\"))?.to_owned()",
        render_borrowed_expr(expr)
    )
}

fn render_return_step(value: &AxReturnPlan, route_response: bool, action_response: bool) -> String {
    if route_response {
        return match value {
            AxReturnPlan::Expr(expr) | AxReturnPlan::Json(expr) => format!(
                "    Ok(__ax_finalize_response(AxHttpResponse::json(200, &json!({})).map_err(|error| AxRuntimeError::message(error.to_string()))?, __ax_headers, __ax_cookies))\n",
                render_borrowed_expr(expr)
            ),
            AxReturnPlan::Redirect { target, status } => match status {
                Some(status) => format!(
                    "    Ok(__ax_finalize_response(AxHttpResponse::redirect_with_status({status}, {}), __ax_headers, __ax_cookies))\n",
                    render_redirect_target(target)
                ),
                None => format!(
                    "    Ok(__ax_finalize_response(AxHttpResponse::redirect({}), __ax_headers, __ax_cookies))\n",
                    render_redirect_target(target)
                ),
            },
            AxReturnPlan::PrivateResponse { .. } | AxReturnPlan::PublicResponse { .. } => "    Err(AxRuntimeError::message(\"invalid binary return location\"))\n".into(),
            AxReturnPlan::NoContent => {
                "    Ok(__ax_finalize_response(AxHttpResponse::no_content(), __ax_headers, __ax_cookies))\n".to_string()
            }
            AxReturnPlan::NotFound => {
                "    Ok(__ax_finalize_response(AxHttpResponse::text(404, \"not found\"), __ax_headers, __ax_cookies))\n".to_string()
            }
            AxReturnPlan::Forbidden => {
                "    Ok(__ax_finalize_response(AxHttpResponse::json(403, &json!({\"error\":\"forbidden\"})).map_err(|error| AxRuntimeError::message(error.to_string()))?, __ax_headers, __ax_cookies))\n".to_string()
            }
            AxReturnPlan::Ok => {
                "    Ok(__ax_finalize_response(AxHttpResponse::json(200, &ok_payload()).map_err(|error| AxRuntimeError::message(error.to_string()))?, __ax_headers, __ax_cookies))\n".to_string()
            }
        };
    }

    if action_response {
        return match value {
            AxReturnPlan::Expr(expr) | AxReturnPlan::Json(expr) => format!(
                "    Ok(AxActionOutput::new(__ax_action_payload(json!({}), __ax_patches, __ax_invalidations, __ax_redirect, true)).with_cookies(__ax_cookies))\n",
                render_borrowed_expr(expr)
            ),
            AxReturnPlan::PrivateResponse { .. } | AxReturnPlan::PublicResponse { .. } => "    Err(AxRuntimeError::message(\"invalid binary return location\"))\n".into(),
            AxReturnPlan::Ok
            | AxReturnPlan::NoContent
            | AxReturnPlan::NotFound
            | AxReturnPlan::Forbidden => {
                "    Ok(AxActionOutput::new(__ax_action_payload(ok_payload(), __ax_patches, __ax_invalidations, __ax_redirect, true)).with_cookies(__ax_cookies))\n".to_string()
            }
            AxReturnPlan::Redirect { target, .. } => format!(
                "    Ok(AxActionOutput::new(__ax_action_payload(ok_payload(), __ax_patches, __ax_invalidations, Some({}), false)).with_cookies(__ax_cookies))\n",
                render_redirect_target(target)
            ),
        };
    }

    match value {
        AxReturnPlan::PrivateResponse { .. } | AxReturnPlan::PublicResponse { .. } => {
            "    Err(AxRuntimeError::message(\"invalid private binary return location\"))\n".into()
        }
        AxReturnPlan::Expr(expr) | AxReturnPlan::Json(expr) => {
            format!("    Ok(json!({}))\n", render_borrowed_expr(expr))
        }
        AxReturnPlan::Ok
        | AxReturnPlan::NoContent
        | AxReturnPlan::NotFound
        | AxReturnPlan::Forbidden
        | AxReturnPlan::Redirect { .. } => "    Ok(ok_payload())\n".to_string(),
    }
}

fn render_action_require_fallback(fallback: Option<&AxReturnPlan>) -> String {
    match fallback {
        Some(AxReturnPlan::PrivateResponse { .. } | AxReturnPlan::PublicResponse { .. }) => "        return Err(AxRuntimeError::message(\"invalid binary fallback\"));\n".into(),
        Some(AxReturnPlan::Expr(expr)) | Some(AxReturnPlan::Json(expr)) => {
            if let Some(fields) = render_invalid_call_fields(expr) {
                return format!("        let __ax_error_value = json!({{\"fields\": {fields}}});\n        return Ok(AxActionOutput::new(__ax_action_error_payload(\"Invalid input.\".to_string(), __ax_error_value, 422, __ax_redirect)).with_cookies(__ax_cookies));\n");
            }
            if let Some(message) = render_error_call_message(expr) {
                format!(
                    "        let __ax_error_message = ({message}).to_string();\n        let __ax_error_value = json!(&__ax_error_message);\n        return Ok(AxActionOutput::new(__ax_action_error_payload(__ax_error_message, __ax_error_value, 422, __ax_redirect)).with_cookies(__ax_cookies));\n"
                )
            } else {
                let value = format!("json!({})", render_borrowed_expr(expr));
                format!(
                    "        let __ax_error_value = {value};\n        let __ax_error_message = __ax_error_value.get(\"message\").or_else(|| __ax_error_value.get(\"error\")).and_then(Value::as_str).unwrap_or(\"Action requirement failed.\").to_string();\n        return Ok(AxActionOutput::new(__ax_action_error_payload(__ax_error_message, __ax_error_value, 422, __ax_redirect)).with_cookies(__ax_cookies));\n"
                )
            }
        }
        Some(AxReturnPlan::Redirect { target, .. }) => {
            let value = render_string_expr(target);
            format!(
                "        let __ax_error_message = {value};\n        let __ax_error_value = json!(&__ax_error_message);\n        return Ok(AxActionOutput::new(__ax_action_error_payload(__ax_error_message, __ax_error_value, 422, __ax_redirect)).with_cookies(__ax_cookies));\n"
            )
        }
        Some(AxReturnPlan::NotFound) => "        return Err(AxRuntimeError::NotFound);\n".to_string(),
        Some(AxReturnPlan::Forbidden) => "        return Ok(AxActionOutput::new(__ax_action_error_payload(\"forbidden\".to_string(), json!({\"error\":\"forbidden\"}), 403, __ax_redirect)).with_cookies(__ax_cookies));\n".to_string(),
        Some(AxReturnPlan::Ok) | Some(AxReturnPlan::NoContent) | None => "        return Ok(AxActionOutput::new(__ax_action_error_payload(\"Action requirement failed.\".to_string(), json!(\"Action requirement failed.\"), 422, __ax_redirect)).with_cookies(__ax_cookies));\n".to_string(),
    }
}

fn render_require_fallback(fallback: Option<&AxReturnPlan>) -> String {
    let response = match fallback {
        Some(AxReturnPlan::PrivateResponse { .. } | AxReturnPlan::PublicResponse { .. }) => "axonyx_runtime::private_binary_failure()".into(),
        Some(AxReturnPlan::Expr(expr)) | Some(AxReturnPlan::Json(expr)) => {
            if let Some(fields) = render_invalid_call_fields(expr) {
                format!("AxHttpResponse::json(422, &json!({{\"error\": \"invalid_input\", \"message\": \"Invalid input.\", \"fields\": {fields}}})).map_err(|error| AxRuntimeError::message(error.to_string()))?")
            } else if let Some(message) = render_error_call_message(expr) {
                format!(
                    "AxHttpResponse::json(401, &json!({{\"error\": {message}}})).map_err(|error| AxRuntimeError::message(error.to_string()))?"
                )
            } else {
                format!(
                    "AxHttpResponse::json(401, &json!({})).map_err(|error| AxRuntimeError::message(error.to_string()))?",
                    render_borrowed_expr(expr)
                )
            }
        }
        Some(AxReturnPlan::Redirect { target, status }) => match status {
            Some(status) => format!(
                "AxHttpResponse::redirect_with_status({status}, {})",
                render_owned_expr(target)
            ),
            None => format!("AxHttpResponse::redirect({})", render_owned_expr(target)),
        },
        Some(AxReturnPlan::NoContent) => "AxHttpResponse::no_content()".to_string(),
        Some(AxReturnPlan::NotFound) => "AxHttpResponse::text(404, \"not found\")".to_string(),
        Some(AxReturnPlan::Forbidden) => "AxHttpResponse::json(403, &json!({\"error\":\"forbidden\"})).map_err(|error| AxRuntimeError::message(error.to_string()))?".to_string(),
        Some(AxReturnPlan::Ok) => "AxHttpResponse::json(200, &ok_payload()).map_err(|error| AxRuntimeError::message(error.to_string()))?".to_string(),
        None => "AxHttpResponse::json(401, &json!({\"error\":\"unauthorized\"})).map_err(|error| AxRuntimeError::message(error.to_string()))?".to_string(),
    };

    format!("        return Ok(__ax_finalize_response({response}, __ax_headers, __ax_cookies));\n")
}

fn render_invalid_call_fields(expr: &AxRustExpr) -> Option<String> {
    let inner = expr
        .code
        .trim()
        .strip_prefix("invalid(")?
        .strip_suffix(')')?;
    let args = split_codegen_args(inner);
    let [fields] = args.as_slice() else {
        return None;
    };
    if fields.trim().is_empty() {
        return None;
    }
    Some(render_borrowed_expr(&AxRustExpr::new(*fields)))
}

fn render_error_call_message(expr: &AxRustExpr) -> Option<String> {
    let code = expr.code.trim();
    let inner = code.strip_prefix("error(")?.strip_suffix(')')?.trim();
    let args = split_codegen_args(inner);
    let [message] = args.as_slice() else {
        return None;
    };
    if message.is_empty() {
        return None;
    }
    Some(render_borrowed_expr(&AxRustExpr::new(*message)))
}

fn render_context_lookup(code: &str) -> Option<String> {
    if !code.split('.').all(|part| {
        let mut chars = part.chars();
        chars
            .next()
            .is_some_and(|ch| ch == '_' || ch.is_alphabetic())
            && chars.all(|ch| ch == '_' || ch.is_alphanumeric())
    }) {
        return None;
    }
    let (source, field) = code.split_once('.')?;
    match source {
        "params" => Some(format!("&context.param({field:?})?")),
        "query" => Some(format!("&context.query({field:?})?")),
        "request" => render_request_lookup(field),
        "Auth" => render_auth_lookup(field),
        _ => None,
    }
}

// Rewrite token spans, not substrings: literals and same-named record fields
// must survive unchanged, including inside nested groups and JSON macros.
fn render_context_members(code: &str) -> String {
    use proc_macro2::{TokenStream, TokenTree};
    fn collect(tokens: TokenStream, edits: &mut Vec<(usize, usize, String)>) {
        let tokens: Vec<_> = tokens.into_iter().collect();
        for (index, token) in tokens.iter().enumerate() {
            if let TokenTree::Group(group) = token {
                collect(group.stream(), edits);
            }
            if (index > 0
                && matches!(&tokens[index - 1], TokenTree::Punct(p) if p.as_char() == '.'))
                || (index > 1
                    && matches!(&tokens[index - 1], TokenTree::Punct(p) if p.as_char() == ':')
                    && matches!(&tokens[index - 2], TokenTree::Punct(p) if p.as_char() == ':'))
            {
                continue;
            }
            let TokenTree::Ident(root) = token else {
                continue;
            };
            let mut path = root.to_string();
            if !matches!(path.as_str(), "query" | "params" | "request" | "Auth") {
                continue;
            }
            let mut end = index;
            while let (Some(TokenTree::Punct(dot)), Some(TokenTree::Ident(field))) =
                (tokens.get(end + 1), tokens.get(end + 2))
            {
                if dot.as_char() != '.' {
                    break;
                }
                path.push('.');
                path.push_str(&field.to_string());
                end += 2;
                if let Some(value) = render_context_lookup(&path) {
                    edits.push((
                        root.span().byte_range().start,
                        tokens[end].span().byte_range().end,
                        format!("({}).to_owned()", value.trim_start_matches('&')),
                    ));
                    break;
                }
            }
        }
    }
    let Ok(tokens) = code.parse::<TokenStream>() else {
        return code.to_string();
    };
    let mut edits = Vec::new();
    collect(tokens, &mut edits);
    edits.sort_by_key(|(start, _, _)| *start);
    let mut output = String::new();
    let mut cursor = 0;
    for (start, end, value) in edits {
        output.push_str(&code[cursor..start]);
        output.push_str(&value);
        cursor = end;
    }
    output.push_str(&code[cursor..]);
    output
}

// Lowering preserves optional access until the handler knows whether a binding
// came from an untyped JSON query or from a typed Rust value.
fn rewrite_optional_json_members(
    code: &str,
    json_bindings: &std::collections::BTreeSet<String>,
) -> String {
    use proc_macro2::{Delimiter, TokenStream, TokenTree};

    fn collect(
        tokens: TokenStream,
        json_bindings: &std::collections::BTreeSet<String>,
        edits: &mut Vec<(usize, usize, String)>,
    ) {
        let tokens: Vec<_> = tokens.into_iter().collect();
        let mut index = 0;
        while index < tokens.len() {
            if matches!(&tokens[index], TokenTree::Ident(name) if name == "__ax_optional_member") {
                if let Some(TokenTree::Group(group)) = tokens.get(index + 1) {
                    if group.delimiter() == Delimiter::Parenthesis {
                        let args = group.stream().to_string();
                        if let Some((object, property)) = split_codegen_binary_args(&args) {
                            if let Ok(property) = serde_json::from_str::<String>(property) {
                                let object = object.trim();
                                let replacement = if json_bindings.contains(object) {
                                    format!("__ax_json_optional_member(&{object}, {property:?})")
                                } else {
                                    format!("{object}.{property}")
                                };
                                edits.push((
                                    tokens[index].span().byte_range().start,
                                    group.span().byte_range().end,
                                    replacement,
                                ));
                                index += 2;
                                continue;
                            }
                        }
                    }
                }
            }
            if let TokenTree::Group(group) = &tokens[index] {
                collect(group.stream(), json_bindings, edits);
            }
            index += 1;
        }
    }

    let Ok(tokens) = code.parse::<TokenStream>() else {
        return code.to_string();
    };
    let mut edits = Vec::new();
    collect(tokens, json_bindings, &mut edits);
    edits.sort_by_key(|(start, _, _)| *start);
    let mut output = String::new();
    let mut cursor = 0;
    for (start, end, replacement) in edits {
        output.push_str(&code[cursor..start]);
        output.push_str(&replacement);
        cursor = end;
    }
    output.push_str(&code[cursor..]);
    output
}

fn render_auth_lookup(field: &str) -> Option<String> {
    match field {
        "bearer" => Some("&AxAuth::bearer(request).unwrap_or_default()".to_string()),
        "session" => Some("&AxAuth::session(request).unwrap_or_default()".to_string()),
        "signedSession" => Some(
            "&AxAuth::signed_session(request, &runtime.env().secret(\"session_key\")?).unwrap_or_default()"
                .to_string(),
        ),
        "subject" => Some(
            "__ax_session.as_ref().map(|session| session.subject.as_str()).unwrap_or_default()"
                .to_string(),
        ),
        _ => None,
    }
}

fn render_request_lookup(field: &str) -> Option<String> {
    match field {
        "method" => Some("&request.method".to_string()),
        "target" => Some("&request.target".to_string()),
        "body" => Some("&request.body_text_lossy()".to_string()),
        _ => {
            let (group, key) = field.split_once('.')?;
            match group {
                "cookies" => Some(format!(
                    "&request.cookie_value({key:?}).unwrap_or_default()"
                )),
                "headers" => Some(format!(
                    "&request.header_value({:?}).unwrap_or_default()",
                    denormalize_header_key(key)
                )),
                "form" => Some(format!("&request.form_value({key:?}).unwrap_or_default()")),
                "json" => Some(format!(
                    "&request.json_field_string({key:?}).unwrap_or_default()"
                )),
                _ => None,
            }
        }
    }
}

fn denormalize_header_key(key: &str) -> String {
    key.replace('_', "-")
}

fn render_filter_op(op: AxQueryFilterOpPlan) -> &'static str {
    match op {
        AxQueryFilterOpPlan::Eq => "AxQueryFilterOp::Eq",
        AxQueryFilterOpPlan::Ne => "AxQueryFilterOp::Ne",
        AxQueryFilterOpPlan::In => "AxQueryFilterOp::In",
        AxQueryFilterOpPlan::NotIn => "AxQueryFilterOp::NotIn",
        AxQueryFilterOpPlan::IsNull => "AxQueryFilterOp::IsNull",
        AxQueryFilterOpPlan::IsNotNull => "AxQueryFilterOp::IsNotNull",
    }
}

fn render_order_direction(direction: AxQueryOrderDirectionPlan) -> &'static str {
    match direction {
        AxQueryOrderDirectionPlan::Asc => "AxQueryOrderDirection::Asc",
        AxQueryOrderDirectionPlan::Desc => "AxQueryOrderDirection::Desc",
    }
}

fn render_option_u32(value: Option<u32>) -> String {
    match value {
        Some(value) => format!("Some({value})"),
        None => "None".to_string(),
    }
}

fn input_struct_name(rust_fn: &str) -> String {
    let (prefix, suffix) = rust_fn
        .strip_prefix("action_")
        .map(|suffix| ("Action", suffix))
        .or_else(|| {
            rust_fn
                .strip_prefix("route_")
                .map(|suffix| ("Route", suffix))
        })
        .unwrap_or(("Handler", rust_fn));
    let mut out = String::from(prefix);

    for part in suffix.split('_').filter(|part| !part.is_empty()) {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            out.push(first.to_ascii_uppercase());
            out.extend(chars.map(|ch| ch.to_ascii_lowercase()));
        }
    }

    out.push_str("Input");
    out
}

pub mod prelude {
    pub use super::compile_backend_ax_to_module;
    pub use super::compile_backend_sources_to_module;
    pub use super::generate_backend_module;
    pub use super::validate_action_context;
    pub use super::AxBackendBundleError;
    pub use super::AxBackendCodegenError;
    pub use super::AxBackendCompileError;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ax_ast::prelude::AxExpr;
    use crate::ax_backend_ast::prelude::*;
    use crate::ax_backend_lowering::lower_backend_document;

    #[test]
    fn optional_members_of_raw_query_records_use_null_safe_json_lookup() {
        let source = r#"action Probe() {
  data missing = db.users.where({ id: "missing" }).first()
  data user = db.users.where({ id: "known" }).first()
  return json({ existing: user?.role ?? "none", absent: missing?.role ?? "none", literal: "user?.role" })
}"#;
        let module = compile_backend_ax_to_module(source).unwrap();
        assert!(module.contains("__ax_json_optional_member(&user, \"role\")"));
        assert!(module.contains("__ax_json_optional_member(&missing, \"role\")"));
        assert!(module.contains("\"user?.role\".to_string()"));
        assert!(!module.contains("(user.role).unwrap_or"));
        syn::parse_file(&module).unwrap();

        let typed = compile_backend_ax_to_module(
            "type User {\n  role: String\n}\nquery loadUser() -> User {\n  return db.users.first()\n}\nroute GET \"/typed\" {\n  data user = loadUser()\n  return json(user?.role)\n}",
        )
        .unwrap();
        assert!(typed.contains("json!(&user.role)"));
        assert!(!typed.contains("__ax_json_optional_member(&user"));

        let helper = compile_backend_ax_to_module(
            "type User {\n  role: String\n}\nexport fn userRole(user: User) -> String {\n  return user?.role\n}",
        )
        .unwrap();
        assert!(helper.contains("user.role"));
        assert!(!helper.contains("__ax_optional_member("));
    }

    #[test]
    fn action_page_context_is_rejected_before_generating_invalid_rust() {
        for (scope, member) in [("params", "id"), ("query", "mode")] {
            let source = format!(
                "action Save(id: String) {{\n  require input.id == {scope}.{member} else notFound()\n  return redirect(\"/admin/posts\")\n}}"
            );
            assert!(matches!(
                compile_backend_ax_to_module(&source),
                Err(AxBackendCompileError::Codegen(
                    AxBackendCodegenError::ActionContextUnavailable { scope: found, .. }
                )) if found == scope
            ));
        }
        let source = r#"action Save(id: String) {
  data payload = { literal: "params.id", nested: { note: "query.mode" } }
  require input.id != "" else notFound()
  return redirect("/admin/posts")
}"#;
        assert!(compile_backend_ax_to_module(source).is_ok());
    }

    #[test]
    fn request_members_are_lowered_inside_composite_expressions_only() {
        let source = r#"route POST "/guard/:id" {
  require query.key == "fixture-only" && params.id == "allowed" else forbidden()
  require request.method == "POST" && request.headers.x_fixture == "yes" else forbidden()
  require query.mode in ["preview", "compiled"] else forbidden()
  return json({ key: query.key, literal: "query.key params.id request.method", size: query.key.length })
}"#;
        let module = compile_backend_ax_to_module(source).unwrap();
        assert!(module.contains("context.query(\"key\")?"));
        assert!(module.contains("context.param(\"id\")?"));
        assert!(module.contains("request.header_value(\"x-fixture\")"));
        assert!(module.contains("\"query.key params.id request.method\".to_string()"));
        syn::parse_file(&module).unwrap();
        for source in [
            "record.query.key",
            "module::query.key",
            r#""🙂 query.key""#,
            "record.request.headers.x_fixture",
        ] {
            assert_eq!(render_context_members(source), source);
        }
        assert!(render_context_lookup("query.key == other").is_none());
        assert!(render_context_lookup("query.key.to_string()").is_none());
        assert_eq!(
            render_context_members(r#"json!({"🙂": query.key})"#),
            r#"json!({"🙂": (context.query("key")?).to_owned()})"#
        );
        let source = "route GET \"/account\" {\n  require Auth.subject != \"\" else forbidden()\n  return json({ subject: Auth.subject })\n}";
        let module = compile_backend_ax_to_module(source).unwrap();
        assert!(module.contains("let __ax_session = runtime.load_session(request)?"));
        let source = "route GET \"/account\" {\n  return json({ subject: Auth.subject })\n}";
        assert!(compile_backend_ax_to_module(source)
            .unwrap()
            .contains("let __ax_session = runtime.load_session(request)?"));
        let source = "fn helper() -> Bool {\n  return Auth.subject != \"\"\n}";
        assert!(matches!(
            compile_backend_ax_to_module(source),
            Err(AxBackendCompileError::Codegen(
                AxBackendCodegenError::AuthSubjectOutsideRequestHandler { .. }
            ))
        ));
        let source = "route GET \"/literal\" {\n  return json(\"Auth.subject\")\n}";
        assert!(!compile_backend_ax_to_module(source)
            .unwrap()
            .contains("runtime.load_session(request)?"));
    }

    #[test]
    fn record_input_contracts_reject_unsupported_carriers_and_optional_top_level() {
        for ty in [
            "Decimal",
            "Set<String>",
            "Result<String, String>",
            "Json",
            "Public<String>",
        ] {
            let source = format!("export type PostInput {{\n  title: String\n  bad: {ty}\n}}\naction Save(post: PostInput) {{\n  return input.post\n}}");
            let error = compile_backend_ax_to_module(&source).unwrap_err();
            assert!(
                matches!(
                    error,
                    AxBackendCompileError::Codegen(
                        AxBackendCodegenError::UnsupportedRequestRecordInput { .. }
                    )
                ),
                "{error}"
            );
            assert!(error.to_string().contains("PostInput.bad"));
        }
        let source = "export type PostInput {\n  title: String\n}\naction Save(post?: PostInput) {\n  return input.post\n}";
        let error = compile_backend_ax_to_module(source).unwrap_err();
        assert!(
            matches!(
                error,
                AxBackendCompileError::Codegen(
                    AxBackendCodegenError::UnsupportedRequestRecordInput { .. }
                )
            ),
            "{error}"
        );
        assert!(error.to_string().contains("must be required"));
    }

    #[test]
    fn record_action_and_api_inputs_use_shared_contract_decoder() {
        let source = r#"
export type PostInput {
  title: String
  tags: String[]
}
action Save(post: PostInput) {
  return input.post
}
route POST "/api/posts" {
  input:
    post: PostInput
  return json(input.post)
}
"#;
        let module = compile_backend_ax_to_module(source).unwrap();
        assert_eq!(module.matches("axonyx_runtime::input::decode_record(Some(request), None, \"post\", \"PostInput\", __ax_api_contract_context())?").count(), 2);
        assert!(module.contains("serde_json::from_value::<PostInput>"));
    }

    #[test]
    fn numeric_input_errors_are_typed_for_required_optional_and_default_fields() {
        for rust_ty in ["i64", "u64", "f64"] {
            for (optional, default) in [
                (false, None),
                (true, None),
                (false, Some(AxRustExpr::new("7"))),
            ] {
                let field = AxFieldPlan {
                    name: "count".to_string(),
                    rust_ty: rust_ty.to_string(),
                    optional,
                    default,
                };
                let rendered = render_input_field(&field, "raw");
                assert!(rendered.contains("AxRuntimeError::invalid_input(\"count\")"));
                assert!(!rendered.contains("AxRuntimeError::message"));
                assert!(!rendered.contains("received"));
                if optional || field.default.is_some() {
                    assert!(rendered.contains(".transpose()?.unwrap_or("));
                }
            }
        }
    }

    #[test]
    fn backend_addition_compiles_without_consuming_string_operands() {
        let directory = std::env::temp_dir().join(format!(
            "axonyx-addition-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let source = directory.join("addition.rs");
        let binary = directory.join(format!("addition{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&source, format!("{BACKEND_ADDITION_HELPER}\n{}", r#"
fn main() {
    let email = "foundry@example.com".to_string();
    let prefix = "register:".to_string();
    assert_eq!(__ax_add(&prefix, &email), "register:foundry@example.com");
    assert_eq!(__ax_add(&__ax_add(&prefix, &email), &"!".to_string()), "register:foundry@example.com!");
    assert_eq!(__ax_add(&"".to_string(), &email), email);
    assert_eq!(prefix, "register:");
    assert_eq!(email, "foundry@example.com");
    assert_eq!(__ax_add(&2, &3), 5);
    assert_eq!(__ax_add(&2_i64, &3_i64), 5_i64);
    assert_eq!(__ax_add(&2_u64, &3_u64), 5_u64);
    assert_eq!(__ax_add(&2.5_f64, &3.0_f64), 5.5_f64);
    assert_eq!(__ax_add(&"Count: ".to_string(), &42_i64), "Count: 42");
    assert_eq!(__ax_add(&42_i64, &" items".to_string()), "42 items");
    assert_eq!(__ax_add(&"enabled=".to_string(), &true), "enabled=true");
    assert_eq!(__ax_add(&false, &"!".to_string()), "false!");
    assert_eq!(__ax_add(&"ratio=".to_string(), &2.5_f64), "ratio=2.5");
    assert_eq!(__ax_add(&"zero=".to_string(), &-0.0_f64), "zero=0");
    assert_eq!(__ax_add(&2_i64, &0.5_f64), 2.5_f64);
    assert_eq!(__ax_add(&0.5_f64, &2_i64), 2.5_f64);
    assert_eq!(__ax_add(&2_i64, &3), 5_i64);
}
"#)).unwrap();
        let compilation = std::process::Command::new("rustc")
            .arg("--edition=2021")
            .arg(&source)
            .arg("-o")
            .arg(&binary)
            .output()
            .unwrap();
        let execution = compilation
            .status
            .success()
            .then(|| std::process::Command::new(&binary).output().unwrap());
        std::fs::remove_dir_all(&directory).unwrap();
        assert!(
            compilation.status.success(),
            "{}",
            String::from_utf8_lossy(&compilation.stderr)
        );
        assert!(execution.unwrap().status.success());
    }

    #[test]
    fn lowers_addition_in_hooks_and_domain_helpers() {
        let module = compile_backend_ax_to_module(
            r#"
export fn join(left: String, right: String) -> String {
  return left + right
}
export fn sum(left: Int, right: Int) -> Int {
  return left + right
}
route POST "/api/register" {
  input:
    email: String
  before Login.throttle("register:" + input.email, 10, 60)
  return json(input.email)
}
"#,
        )
        .expect("addition should compile");
        assert!(module.contains("__ax_add(&(left), &(right))"));
        assert!(module.contains("__ax_add(&(\"register:\".to_string()), &(input.email))"));
    }

    #[test]
    fn compiles_canonical_scalar_action_and_route_inputs() {
        let module = compile_backend_ax_to_module(
            r#"
action Probe(id: Int, ratio: Float, amount: Number, enabled: Bool) {
  return ok()
}
route POST "/api/probe" {
  input:
    id: Int
    enabled: Bool
  return json(input.id)
}
"#,
        )
        .expect("canonical input aliases should compile");
        for field in [
            "pub id: i64",
            "pub ratio: f64",
            "pub amount: f64",
            "pub enabled: bool",
        ] {
            assert!(module.contains(field), "missing mapped input: {field}");
        }
        assert!(!module.contains("pub id: Int"));
    }

    #[test]
    fn invalid_guard_emits_field_errors_without_changing_auth_status() {
        let module = compile_backend_ax_to_module(
            r#"
action Register(email: String) {
  require Validate.email(input.email) else invalid({email: "Email is required."})
  return ok()
}
route POST "/api/register" {
  input:
    email: String
  require input.email != "" else invalid({email: "Email is required."})
  return json("ok")
}
"#,
        )
        .expect("validation guards should compile");
        assert!(module.contains("AxHttpResponse::json(422"));
        assert!(module.contains("invalid_input"));
        assert!(module.contains("Email is required."));
        assert!(module.contains("axonyx_runtime::validation::email"));
        assert!(!module.contains("Validate::"));
        assert!(!module.contains("&invalid("));
        let auth = render_require_fallback(Some(&AxReturnPlan::Expr(AxRustExpr::new(
            "error(\"Unauthorized\")",
        ))));
        assert!(auth.contains("AxHttpResponse::json(401"));
    }

    #[test]
    fn error_fallback_arguments_respect_strings_and_nested_calls() {
        for code in [
            r#"error("silver, bronze, gold".to_string())"#,
            r#"error("say \"silver, gold\"".to_string())"#,
            r#"error(message("silver".to_string(), "gold".to_string()))"#,
        ] {
            assert!(
                render_error_call_message(&AxRustExpr::new(code)).is_some(),
                "{code}"
            );
        }
        for code in ["error()", r#"error("first", "second")"#] {
            assert!(render_error_call_message(&AxRustExpr::new(code)).is_none());
        }
    }

    #[test]
    fn compiles_global_membership_and_comma_message_fallbacks() {
        let module = compile_backend_ax_to_module(
            r#"
backend
  data themes = ["silver", "bronze", "gold"]
action SetTheme(theme: String) {
  data allowed = input.theme in themes
  require allowed else error "Choose silver, bronze, or gold."
  return ok()
}
route POST "/api/theme" {
  input:
    theme: String
  require input.theme in themes else error("Choose silver, bronze, or gold.")
  return json(input.theme)
}
"#,
        )
        .expect("global membership and comma messages should compile");
        assert!(module.contains("match (serde_json::json!(themes)).as_array()"));
        assert!(!module.contains("json!(&error("));
        assert!(module.contains("Choose silver, bronze, or gold."));
    }

    #[test]
    fn generates_rust_records_for_canonical_backend_types() {
        let module = compile_backend_ax_to_module(
            r#"
export type Author {
  id: Uuid
  name: String
}

export type Post {
  title: String
  summary?: String
  author: Author
  score: Number
  amount: Decimal
  views: Int
  ratio: Float
  published: Bool
  createdAt: DateTime
  birthday: Date
  publishAt: Time
  image: Bytes
  metadata: Json
  tags: Set<String>
  labels: Map<String, String>
  result: Result<String, String>
  publicSlug: Public<String>
  secretDraft: Secret<String>
}

export fn emptyPosts() -> Post[] {
  return []
}

loader PostsList() -> Post[] {
  return []
}
"#,
        )
        .expect("backend contracts should compile");

        for expected in [
            "pub struct Author {",
            "axonyx_runtime::serde::Serialize",
            "#[serde(crate = \"axonyx_runtime::serde\")]",
            "pub id: String,",
            "pub summary: Option<String>,",
            "pub author: Author,",
            "pub score: f64,",
            "pub amount: AxDecimal,",
            "pub views: i64,",
            "pub image: Vec<u8>,",
            "pub metadata: Value,",
            "pub tags: std::collections::BTreeSet<String>,",
            "pub labels: BTreeMap<String, String>,",
            "pub result: Result<String, String>,",
            "pub publicSlug: String,",
            "pub secretDraft: String,",
            "pub fn emptyPosts() -> Result<Vec<Post>, AxRuntimeError>",
        ] {
            assert!(module.contains(expected), "missing `{expected}`\n{module}");
        }
    }

    #[test]
    fn generates_serde_compatible_rust_enums_for_literal_unions() {
        let module = compile_backend_ax_to_module(
            r#"
export type Theme = "silver" | "bronze" | "warm-gold"

export type Settings {
  theme: Theme
}
"#,
        )
        .expect("literal union contract should compile");

        assert!(module.contains("pub enum Theme"));
        assert!(module.contains("#[serde(rename = \"silver\")]\n    Silver"));
        assert!(module.contains("#[serde(rename = \"warm-gold\")]\n    WarmGold"));
        assert!(module.contains("pub theme: Theme"));
    }

    #[test]
    fn validates_backend_type_contract_boundaries() {
        let unknown = compile_backend_ax_to_module(
            "export type Post {\n  author: Missing\n}\nloader Posts() {\n  return []\n}",
        )
        .expect_err("unknown record should fail");
        assert!(unknown
            .to_string()
            .contains("unknown backend type `Missing`"));

        let signal = compile_backend_ax_to_module(
            "export type Post {\n  title: Signal<String>\n}\nloader Posts() {\n  return []\n}",
        )
        .expect_err("state wrapper should not be a data contract field");
        assert!(signal.to_string().contains("cannot use `Signal<String>`"));

        let map = compile_backend_ax_to_module(
            "export type Post {\n  values: Map<Number, String>\n}\nloader Posts() {\n  return []\n}",
        )
        .expect_err("floating point map key should fail");
        assert!(map.to_string().contains("ordered collection key"));
    }

    #[test]
    fn rejects_inline_recursive_records_but_allows_list_recursion() {
        let recursive = compile_backend_ax_to_module(
            "export type Node {\n  next: Optional<Node>\n}\nloader Nodes() {\n  return []\n}",
        )
        .expect_err("inline recursive record should fail");
        assert!(recursive.to_string().contains("recursive backend type"));

        compile_backend_ax_to_module(
            "export type Node {\n  children: List<Node>\n}\nloader Nodes() {\n  return []\n}",
        )
        .expect("Vec-backed recursion should be finite");
    }

    #[test]
    fn rejects_duplicate_contracts_across_backend_sources() {
        let error = compile_backend_sources_to_module(&[
            ("one.ax", "export type Post {\n  title: String\n}"),
            ("two.ax", "export type Post {\n  slug: String\n}"),
        ])
        .expect_err("bundle duplicates should fail");

        assert!(error
            .to_string()
            .contains("duplicate backend type declaration `Post`"));
    }

    #[test]
    fn compiles_transaction_block_into_one_runtime_request() {
        let module = compile_backend_ax_to_module(
            r#"
action publishPost(id: String, title: String) {
  transaction {
    db.posts.where({ id: input.id }).update({ title: input.title, status: "published" })
    db.audit.insert({ post_id: input.id, event: "published" })
    db.drafts.where({ post_id: input.id }).delete()
  }
  return ok()
}
"#,
        )
        .expect("transaction action should compile");

        assert!(module.contains("runtime.transaction(&AxTransactionRequest"));
        assert!(module.contains("AxTransactionOperation::Update(AxUpdateRequest"));
        assert!(module.contains("AxTransactionOperation::Insert(AxInsertRequest"));
        assert!(module.contains("AxTransactionOperation::Delete(AxDeleteRequest"));
        assert!(module.contains("\"posts\".to_string(), false"));
        assert!(module.contains("\"audit\".to_string(), false"));
        assert!(module.contains("\"drafts\".to_string(), false"));
    }

    #[test]
    fn generates_loader_and_action_module_against_runtime_traits() {
        let document = AxBackendDocument::new([
            AxBackendBlock::Loader(AxLoader::new(
                "PostsList",
                [
                    AxBackendStmt::data(
                        "posts",
                        crate::ax_query_ast::prelude::AxQuerySpec::new(
                            crate::ax_query_ast::prelude::AxQuerySource::Stream {
                                collection: "posts".to_string(),
                            },
                        )
                        .limit(20),
                    ),
                    AxBackendStmt::r#return(AxExpr::ident("posts")),
                ],
            )),
            AxBackendBlock::Action(
                AxAction::new("CreatePost")
                    .input([
                        AxField::new("title", "string"),
                        AxField::new("featured", "bool"),
                    ])
                    .body([
                        AxBackendStmt::insert(
                            "posts",
                            [
                                AxAssignment::new("title", AxExpr::ident("input").member("title")),
                                AxAssignment::new(
                                    "featured",
                                    AxExpr::ident("input").member("featured"),
                                ),
                            ],
                        ),
                        AxBackendStmt::r#return("ok"),
                    ]),
            ),
        ]);

        let plan = lower_backend_document(&document).expect("document should lower");
        let module = generate_backend_module(&plan).expect("module should generate");

        assert!(module.contains("use axonyx_runtime::backend_prelude::*;"));
        assert!(module.contains("use axonyx_runtime::server_prelude::*;"));
        assert!(module.contains("#![allow(dead_code, non_snake_case, unused_variables)]"));
        assert!(module.contains(
            "pub fn loader_posts_list(runtime: &impl AxBackendRuntime, context: &AxLoaderContext)"
        ));
        assert!(module.contains("pub fn dispatch_loader(runtime: &impl AxBackendRuntime, name: &str, pattern: &str, request: &AxHttpRequest, args: &[Value])"));
        assert!(module.contains("\"PostsList\" =>"));
        assert!(module.contains("loader_posts_list(runtime, &context).map(Some)"));
        assert!(module.contains("runtime.load(&AxQueryRequest"));
        assert!(module.contains("pub struct ActionCreatePostInput"));
        assert!(module.contains("pub fn action_create_post(runtime: &impl AxBackendRuntime, storage: &impl AxFileStorage, request: &AxHttpRequest, input: &ActionCreatePostInput) -> AxRuntimeResult<AxActionOutput>"));
        assert!(module.contains("runtime.insert(&AxInsertRequest"));
        assert!(module.contains(
            "__ax_push_invalidation(&mut __ax_invalidations, \"posts\".to_string(), false)"
        ));
        assert!(module.contains("Ok(AxActionOutput::new(__ax_action_payload(ok_payload(), __ax_patches, __ax_invalidations, __ax_redirect, true)).with_cookies(__ax_cookies))"));
    }

    #[test]
    fn action_return_redirect_preserves_explicit_target() {
        let module = compile_backend_ax_to_module(
            r#"action Complete() {
  revalidate("/setup")
  return redirect("/admin")
}"#,
        )
        .expect("action redirect should compile");
        assert!(
            module.contains("Some(json!(&\"/admin\".to_string()).as_str()"),
            "{module}"
        );
    }

    #[test]
    fn action_return_redirect_preserves_dynamic_target() {
        let module = compile_backend_ax_to_module(
            r#"action Complete(destination: String) {
  return redirect(input.destination)
}"#,
        )
        .expect("dynamic action redirect should compile");
        assert!(
            module.contains("Some(json!(&input.destination).as_str()"),
            "{module}"
        );
    }

    #[test]
    fn redirects_extract_native_json_string_values_instead_of_serializing_them() {
        for target in ["destination", "alias", "response.url"] {
            let module = compile_backend_ax_to_module(&format!(
                r#"
action Complete() {{
  data destination = Native.call("sample.destination", null)
  data alias = destination
  data response = Native.call("sample.response", null)
  return redirect({target})
}}
"#
            ))
            .expect("native redirect should compile");
            let expression = if target == "response.url" {
                "&response[\"url\"]"
            } else if target == "alias" {
                "&alias"
            } else {
                "&destination"
            };
            assert!(
                module.contains(&format!("Some(json!({expression}).as_str()")),
                "{module}"
            );
            assert!(module.contains("Redirect target must be a string"));
            syn::parse_file(&module).expect("generated redirect must be valid Rust");
        }
    }

    #[test]
    fn api_redirects_extract_native_strings_with_optional_status() {
        for expression in ["redirect(destination)", "redirect(307, destination)"] {
            let module = compile_backend_ax_to_module(&format!(
                r#"
route GET "/go" {{
  data destination = Native.call("sample.destination", null)
  return {expression}
}}
"#
            ))
            .expect("native API redirect should compile");
            assert!(module.contains("json!(&destination).as_str()"), "{module}");
            syn::parse_file(&module).expect("generated API redirect must be valid Rust");
        }
    }

    #[test]
    fn loader_require_stops_before_database_access() {
        let module = compile_backend_ax_to_module(
            r#"
query deniedPosts() {
  require false else error("private policy detail")
  data posts = db.posts.all()
  return posts
}
"#,
        )
        .expect("guarded query should compile");
        let denial = module
            .find("return Err(AxRuntimeError::Unauthorized)")
            .expect("loader must enforce guard");
        let query = module
            .find("runtime.load(&AxQueryRequest")
            .expect("query should compile");
        assert!(denial < query);
        assert!(!module.contains("// require false"));
        assert!(!module.contains("private policy detail"));
        let forbidden = compile_backend_ax_to_module(
            "query restricted() {\n  require false else forbidden()\n  return 1\n}",
        )
        .expect("forbidden query should compile");
        assert!(forbidden.contains("return Err(AxRuntimeError::Forbidden)"));
        let ordinary =
            compile_backend_ax_to_module("query checked() {\n  require false\n  return 1\n}")
                .expect("ordinary requirement should compile");
        assert!(ordinary.contains("Backend requirement was not satisfied"));
    }

    #[test]
    fn query_redirect_guard_lowers_to_typed_runtime_signal() {
        let module = compile_backend_ax_to_module(
            "query privatePage() {\n  require Auth.subject else redirect(\"/login\")\n  return 1\n}",
        )
        .expect("query redirect should compile");
        assert!(module.contains("AxRuntimeError::page_redirect(\"/login\".to_string(), 302)"));
    }

    #[test]
    fn compiles_backend_ax_source_directly_into_module() {
        let module = compile_backend_ax_to_module(
            r#"
loader PostsList
  data posts = db.posts.all()
    where status = "published"
    limit 12
  return posts
"#,
        )
        .expect("source should compile");

        assert!(module.contains(
            "pub fn loader_posts_list(runtime: &impl AxBackendRuntime, context: &AxLoaderContext)"
        ));
        assert!(module.contains("field: \"status\".to_string()"));
        assert!(module.contains("limit: Some(12)"));
    }

    #[test]
    fn query_and_action_not_found_guards_emit_typed_rejections() {
        for source in [
            "query missing() {\n  require false else notFound()\n  return 1\n}",
            "action missing() {\n  require false else notFound()\n  return ok()\n}",
        ] {
            let module = compile_backend_ax_to_module(source).expect("guard should compile");
            assert!(module.contains("return Err(AxRuntimeError::NotFound)"));
            assert!(!module.contains("Backend requirement was not satisfied"));
        }
    }

    #[test]
    fn compiles_action_patch_steps_into_payload_patches() {
        let module = compile_backend_ax_to_module(
            r#"
action SetTheme(theme: string) {
  patch ThemeSwitch.theme = input.theme
  return ok()
}
"#,
        )
        .expect("source should compile");

        assert!(module.contains("let mut __ax_patches: Vec<Value> = Vec::new();"));
        assert!(module.contains("let mut __ax_cookies: Vec<AxCookie> = Vec::new();"));
        assert!(module.contains("__ax_patches.push(json!({\"op\":\"set\""));
        assert!(module.contains("\"signal\":(\"ThemeSwitch.theme\".to_string()).to_string()"));
        assert!(module.contains("\"value\":&input.theme"));
        assert!(module.contains("Ok(AxActionOutput::new(__ax_action_payload(ok_payload(), __ax_patches, __ax_invalidations, __ax_redirect, true)).with_cookies(__ax_cookies))"));
        assert!(!module.contains("// patch"));
    }

    #[test]
    fn compiles_action_cookies_into_the_private_response_channel() {
        let module = compile_backend_ax_to_module(
            r#"
action RememberTheme(theme: string) {
  cookie "theme" = input.theme
  clearCookie("flash")
  return ok()
}
"#,
        )
        .expect("source should compile");

        assert!(module.contains("__ax_cookies.push(AxCookie::new"));
        assert!(module.contains("input.theme"));
        assert!(module.contains("with_max_age(0)"));
        assert!(module.contains("with_cookies(__ax_cookies)"));
    }

    #[test]
    fn compiles_action_invalidations_redirect_and_validation_envelope() {
        let module = compile_backend_ax_to_module(
            r#"
action SaveTheme(theme: string) {
  require input.theme in ["silver", "bronze", "gold"] else error("Theme is required.")
  update settings
    theme: input.theme
    where({ id: 1 })
  revalidate "/settings"
  return ok()
}
"#,
        )
        .expect("source should compile");

        assert!(module.contains("let mut __ax_invalidations: Vec<Value> = Vec::new();"));
        assert!(module.contains("let mut __ax_redirect: Option<String> = None;"));
        assert!(module.contains("__ax_items.contains(&serde_json::json!(input.theme))"));
        assert!(module.contains("serde_json::json!([\"silver\".to_string(), \"bronze\".to_string(), \"gold\".to_string()])"));
        assert!(module.contains("__ax_action_error_payload"));
        assert!(module.contains(
            "__ax_push_invalidation(&mut __ax_invalidations, \"settings\".to_string(), false)"
        ));
        assert!(module.contains("__ax_revalidate_target.starts_with('/')"));
        assert!(module.contains(
            "__ax_push_invalidation(&mut __ax_invalidations, __ax_revalidate_target, true)"
        ));
        assert!(module.contains("\"refreshes\": []"));
    }

    #[test]
    fn compiles_query_function_inputs_into_loader_input_struct() {
        let module = compile_backend_ax_to_module(
            r#"
query loadPosts(status: String) -> Post[]
  data posts = db.posts.all()
    where status = input.status
  return posts
"#,
        )
        .expect("source should compile");

        assert!(module.contains("pub struct HandlerLoaderLoadPostsInput"));
        assert!(module.contains("pub status: String"));
        assert!(module.contains("pub fn loader_load_posts(runtime: &impl AxBackendRuntime, context: &AxLoaderContext, input: &HandlerLoaderLoadPostsInput)"));
        assert!(module.contains("value: json!(&input.status)"));
        assert!(module.contains("__ax_loader_input_field(request, args, 0, \"status\")"));
        assert!(module.contains("if args.len() > 1"));
    }

    #[test]
    fn compiles_exported_domain_functions_into_backend_module() {
        let module = compile_backend_sources_to_module(&[
            (
                "domain.ax",
                r#"
export fn normalizeStatus(status: String) -> String {
  return status
}
"#,
            ),
            (
                "loader.ax",
                r#"
loader PostsList
  data status = normalizeStatus("published")
  return status
"#,
            ),
        ])
        .expect("backend bundle should compile");

        assert!(module
            .contains("pub fn normalizeStatus(status: String) -> Result<String, AxRuntimeError>"));
        assert!(module.contains("return Ok((status).to_string());"));
        assert!(module.contains(
            r#"let status = json!(&normalizeStatus(("published".to_string()).clone())?);"#
        ));
    }

    #[test]
    fn rejects_optional_domain_function_params_until_default_call_lowering_exists() {
        let error = compile_backend_ax_to_module(
            r#"
export fn normalizeStatus(status?: String) -> String {
  return status
}
"#,
        )
        .expect_err("optional helper params should be rejected for now");

        assert_eq!(
            error,
            AxBackendCompileError::Codegen(
                AxBackendCodegenError::UnsupportedFunctionDefaultInput {
                    function: "normalizeStatus".to_string(),
                    field: "status".to_string(),
                }
            )
        );
    }

    #[test]
    fn rejects_query_backed_data_inside_domain_functions() {
        let error = compile_backend_ax_to_module(
            r#"
export fn loadPublishedPosts() -> Value {
  data posts = db.posts.all()
  return posts
}
"#,
        )
        .expect_err("query-backed helper data should be rejected for now");

        assert_eq!(
            error,
            AxBackendCompileError::Codegen(
                AxBackendCodegenError::UnsupportedFunctionQueryBinding {
                    function: "loadPublishedPosts".to_string(),
                    binding: "posts".to_string(),
                }
            )
        );
    }

    #[test]
    fn compiles_db_all_query_source_into_runtime_load() {
        let module = compile_backend_ax_to_module(
            r#"
loader PostsList
  data posts = db.posts.all()
  return posts
"#,
        )
        .expect("source should compile");

        assert!(module.contains("runtime.load(&AxQueryRequest"));
        assert!(module.contains(r#"collection: "posts".to_string()"#));
    }

    #[test]
    fn compiles_raw_sql_query_source_into_runtime_query() {
        let module = compile_backend_ax_to_module(
            r#"
loader PostsList
  data posts = db.query("select * from posts where status = ?", "published")
  return posts
"#,
        )
        .expect("source should compile");

        assert!(module.contains("runtime.query(&AxRawSqlRequest"));
        assert!(module.contains(r#"sql: "select * from posts where status = ?".to_string()"#));
        assert!(module.contains("params: vec![json!("));
        assert!(module.contains("published"));
    }

    #[test]
    fn compiles_loader_params_and_query_into_context_lookups() {
        let module = compile_backend_ax_to_module(
            r#"
loader PostDetail
  data posts = db.posts.all()
    where slug = params.slug
    where status = query.status
    limit 1
  return posts
"#,
        )
        .expect("source should compile");

        assert!(module.contains(
            "pub fn loader_post_detail(runtime: &impl AxBackendRuntime, context: &AxLoaderContext)"
        ));
        assert!(module.contains(r#"value: json!(&context.param("slug")?)"#));
        assert!(module.contains(r#"value: json!(&context.query("status")?)"#));
    }

    #[test]
    fn compiles_runtime_env_access_into_runtime_env_calls() {
        let module = compile_backend_ax_to_module(
            r#"
backend
  env PUBLIC_SITE_URL: Public<String>

loader PostsList
  data db_url = Runtime.Env.secret.db_url
  data app_name = Runtime.Env.public.app_name
  data site_url = env.PUBLIC_SITE_URL
  return app_name
"#,
        )
        .expect("source should compile");

        assert!(module.contains(r#"let db_url = json!(&runtime.env().secret("db_url")?);"#));
        assert!(module.contains(r#"let app_name = json!(&runtime.env().public("app_name")?);"#));
        assert!(
            module.contains(r#"let site_url = json!(&runtime.env().value("PUBLIC_SITE_URL")?);"#)
        );
    }

    #[test]
    fn bundles_multiple_backend_sources_into_single_module() {
        let module = compile_backend_sources_to_module(&[
            (
                "app/backend.ax",
                r#"
backend
  data themes = ["silver", "bronze", "gold"]
"#,
            ),
            (
                "app/posts/loader.ax",
                r#"
loader PostsList
  data posts = db.posts.all()
  return posts
"#,
            ),
            (
                "routes/api/posts.ax",
                r#"
route GET "/api/posts"
  data posts = db.posts.all()
  return posts
"#,
            ),
        ])
        .expect("sources should compile");

        assert!(module.contains(
            "pub fn loader_posts_list(runtime: &impl AxBackendRuntime, context: &AxLoaderContext)"
        ));
        assert!(module.contains(
            r#"let themes = json!(&vec!["silver".to_string(), "bronze".to_string(), "gold".to_string()]);"#
        ));
        assert!(module
            .contains("pub fn route_get_api_posts(runtime: &impl AxBackendRuntime, request: &AxHttpRequest) -> AxRuntimeResult<AxHttpResponse>"));
    }

    #[test]
    fn compiles_route_http_return_helpers_into_responses() {
        let module = compile_backend_ax_to_module(
            r#"
route GET "/api/posts"
  data posts = db.posts.all()
  return json(posts)

route GET "/go"
  return redirect("/next")

route DELETE "/api/posts"
  return noContent()

route GET "/missing"
  return notFound()

route GET "/admin"
  require false else forbidden()
  return json("ok")
"#,
        )
        .expect("source should compile");

        assert!(module.contains("AxRuntimeResult<AxHttpResponse>"));
        assert!(module.contains("AxHttpResponse::json(200, &json!(&posts))"));
        assert!(module.contains(r#"AxHttpResponse::redirect(json!(&"/next".to_string()).as_str()"#));
        assert!(module.contains("AxHttpResponse::no_content()"));
        assert!(module.contains("AxHttpResponse::text(404, \"not found\")"));
        assert!(module.contains("AxHttpResponse::json(403, &json!({\"error\":\"forbidden\"}))"));
    }

    #[test]
    fn compiles_route_response_metadata_into_response_finalizer() {
        let module = compile_backend_ax_to_module(
            r#"
route GET "/api/session"
  require request.cookies.session
  header "Cache-Control" = "no-store"
  cookie "theme" = "gold"
  clearCookie "flash"
  return json("ok")
"#,
        )
        .expect("source should compile");

        assert!(module.contains("let mut __ax_headers: BTreeMap<String, String>"));
        assert!(module.contains(
            "if !__ax_truthy(&json!(&request.cookie_value(\"session\").unwrap_or_default()))"
        ));
        assert!(module.contains("__ax_headers.insert((\"Cache-Control\".to_string()).to_string(), (\"no-store\".to_string()).to_string());"));
        assert!(module.contains("__ax_cookies.push(AxCookie::new((\"theme\".to_string()).to_string(), (\"gold\".to_string()).to_string()).with_path(\"/\"));"));
        assert!(module.contains("__ax_cookies.push(AxCookie::new((\"flash\".to_string()).to_string(), \"\").with_path(\"/\").with_max_age(0));"));
        assert!(module.contains("__ax_finalize_response(AxHttpResponse::json"));
    }

    #[test]
    fn compiles_route_hooks_into_known_response_policies() {
        let module = compile_backend_ax_to_module(
            r#"
route GET "/api/admin"
  before Security.headers
  before Auth.session
  after Cache.noStore
  return json("ok")
"#,
        )
        .expect("source should compile");

        assert!(module.contains(
            "__ax_headers.insert(\"X-Content-Type-Options\".to_string(), \"nosniff\".to_string())"
        ));
        assert!(module.contains(
            "__ax_headers.insert(\"Referrer-Policy\".to_string(), \"strict-origin-when-cross-origin\".to_string())"
        ));
        assert!(module
            .contains("if (AxAuth::session(request).unwrap_or_default()).to_string().is_empty()"));
        assert!(module.contains(
            "__ax_headers.insert(\"Cache-Control\".to_string(), \"no-store\".to_string())"
        ));
    }

    #[test]
    fn compiles_auth_subject_as_one_request_owned_session_load() {
        let module = compile_backend_ax_to_module(
            r#"
route GET "/api/account"
  require Auth.subject else redirect("/login")
  return json(Auth.subject)
"#,
        )
        .expect("source should compile");

        assert_eq!(module.matches("runtime.load_session(request)?").count(), 1);
        assert!(module.contains(
            "__ax_session.as_ref().map(|session| session.subject.as_str()).unwrap_or_default()"
        ));
        assert!(module.contains(r#"AxHttpResponse::redirect("/login".to_string())"#));
    }

    #[test]
    fn loader_auth_uses_server_request_context() {
        let module = compile_backend_ax_to_module("query privatePosts() {\n  require Auth.subject else error(\"private policy\")\n  return 1\n}").expect("request-bound loader should compile");
        assert!(module.contains("let request = context.request()?;"));
        assert!(module.contains("let context = context.with_request(request);"));
        assert!(module.contains("runtime.load_session(request)?"));
        assert!(!module.contains("private policy"));
    }

    #[test]
    fn rejects_auth_subject_outside_request_handlers() {
        let error = compile_backend_ax_to_module(
            r#"
job loadAccount {
  return Auth.subject
}
"#,
        )
        .expect_err("job auth should be rejected");

        assert!(matches!(
            error,
            AxBackendCompileError::Codegen(
                AxBackendCodegenError::AuthSubjectOutsideRequestHandler { .. }
            )
        ));
    }

    #[test]
    fn compiles_route_query_function_call_through_loader_dispatch() {
        let module = compile_backend_ax_to_module(
            r#"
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
"#,
        )
        .expect("route query composition should compile");

        assert!(module.contains("dispatch_loader(runtime, \"resolveUser\", \"/api/me\", request"));
        assert!(module.contains("json!(__ax_session.as_ref().map"));
        assert_eq!(module.matches("runtime.load_session(request)?").count(), 1);
    }

    #[test]
    fn narrows_optional_query_binding_after_direct_require_guard() {
        let module = compile_backend_ax_to_module(
            r#"
type User {
  id: String
  role: String
}

query resolveUser(subject: String) -> User? {
  return db.users.where({ id: input.subject }).first()
}

route GET "/api/admin" -> User {
  require Auth.subject else redirect("/login")
  data user = resolveUser(Auth.subject)
  require user else notFound()
  require user.role == "admin" else forbidden()
  return json(user)
}
"#,
        )
        .expect("optional query result should narrow after its guard");

        assert!(module.contains(
            "let user: Option<User> = serde_json::from_value(dispatch_loader(runtime, \"resolveUser\""
        ));
        assert!(
            module.contains("let user = match user { Some(value) => value, None => unreachable!")
        );
        assert!(module.contains("json!(&(user.role == \"admin\".to_string()))"));
        assert!(module.contains("AxHttpResponse::json(200, &json!(&user))"));
    }

    #[test]
    fn borrows_record_arguments_for_policy_helpers_after_optional_narrowing() {
        let module = compile_backend_ax_to_module(
            r#"
type User {
  id: String
  role: String
}

fn hasRole(user: User, role: String) -> Bool {
  return user.role == role
}

query resolveUser(subject: String) -> User? {
  return db.users.where({ id: input.subject }).first()
}

route GET "/api/admin" -> User {
  require Auth.subject else redirect("/login")
  data user = resolveUser(Auth.subject)
  require user else notFound()
  data isAdmin = hasRole(user, "admin")
  require isAdmin else forbidden()
  return json(user)
}
"#,
        )
        .expect("record policy helper should borrow the narrowed route binding");

        assert!(module
            .contains("fn hasRole(user: &User, role: String) -> Result<bool, AxRuntimeError>"));
        assert!(!module.contains("pub fn hasRole(user: &User"));
        assert!(module.contains("return Ok(user.role == role);"));
        assert!(module.contains(
            r#"let isAdmin = json!(&hasRole(&(user), ("admin".to_string()).clone())?);"#
        ));
        assert!(module.contains("AxHttpResponse::json(200, &json!(&user))"));
        assert!(!module.contains("hasRole(user.clone()"));
    }

    #[test]
    fn rejects_query_function_calls_from_non_request_loaders() {
        let error = compile_backend_ax_to_module(
            r#"
query findUser(subject: String) {
  return db.users.where({ id: input.subject }).first()
}

query currentUser(subject: String) {
  data user = findUser(input.subject)
  return user
}
"#,
        )
        .expect_err("nested query calls need an explicit request context");

        assert!(matches!(
            error,
            AxBackendCompileError::Codegen(
                AxBackendCodegenError::QueryCallOutsideRequestHandler { .. }
            )
        ));
    }

    #[test]
    fn compiles_backend_null_length_and_explicit_record_index() {
        let module = compile_backend_ax_to_module(
            r#"
action Inspect(name: String) {
  data user = db.users.where({id: "missing"}).first()
  require user == null else forbidden()
  require input.name.length <= 120 else forbidden()
  data users = db.users.all()
  require users.length >= 0 else forbidden()
  return json({ role: user["role"], length: input.name.length })
}
"#,
        )
        .unwrap();
        assert!(module.contains("__ax_is_null(&(user))?"));
        assert!(module.contains("__ax_length(&(input.name))?"));
        assert!(module.contains("__ax_length(&(users))?"));
        assert!(module.contains("user[\"role\".to_string()]"));
        assert!(module.contains("value.encode_utf16().count()"));
    }

    #[test]
    fn compiles_typed_optional_query_calls_in_actions_with_transport_context() {
        let source = r#"
type Credential {
  password_hash: String
}
query loadCredential(email: String) -> Credential? {
  return db.credentials.where({email: input.email}).first()
}
action SignIn(email: String, password: String) {
  data credential = loadCredential(input.email)
  data verified = Password.verifyOptional(input.password, credential?.password_hash)
  require verified else forbidden()
  require credential else forbidden()
  return json(credential)
}
"#;
        let module = compile_backend_ax_to_module(source).unwrap();
        assert!(module.contains("let credential: Option<Credential> = serde_json::from_value"));
        assert!(module.contains("dispatch_loader(runtime, \"loadCredential\", __ax_request_path(&request.target), request"));
        assert!(module.contains("credential.as_ref().map(|record| record.password_hash.as_str())"));
        assert!(module.contains("let credential = match credential"));
    }

    #[test]
    fn compiles_require_fallback_into_route_response() {
        let module = compile_backend_ax_to_module(
            r#"
route GET "/api/admin"
  require request.cookies.session else redirect("/login")
  return json("ok")
"#,
        )
        .expect("source should compile");

        assert!(module.contains(
            "if !__ax_truthy(&json!(&request.cookie_value(\"session\").unwrap_or_default()))"
        ));
        assert!(module.contains(r#"AxHttpResponse::redirect("/login".to_string())"#));
    }

    #[test]
    fn compiles_require_not_found_fallback_into_route_response() {
        let module = compile_backend_ax_to_module(
            r#"
route GET "/api/posts/:slug"
  data post = db.posts.first()
    .where({ slug: params.slug })
  require post else notFound()
  return json(post)
"#,
        )
        .expect("source should compile");

        assert!(module.contains("AxHttpResponse::text(404, \"not found\")"));
    }

    #[test]
    fn compiles_typed_join_into_runtime_request() {
        let module = compile_backend_ax_to_module(
            r#"
query loadPosts() -> Post[]
  data posts = db.posts.join(db.authors, { author_id: id }).where({ "authors.active": true }).all()
  return posts
"#,
        )
        .expect("source should compile");

        assert!(module.contains("joins: vec![AxQueryJoinRequest"));
        assert!(module.contains("collection: \"authors\".to_string()"));
        assert!(module.contains("source: \"author_id\".to_string()"));
        assert!(module.contains("target: \"id\".to_string()"));
        assert!(module.contains("field: \"authors.active\".to_string()"));
    }

    #[test]
    fn compiles_guard_fallback_into_route_error_response() {
        let module = compile_backend_ax_to_module(
            r#"
route GET "/api/theme"
  guard(request.query.theme, "Theme is required.")
  return json("ok")
"#,
        )
        .expect("source should compile");

        assert!(module.contains(r#"AxHttpResponse::json(401, &json!({"error":"#));
        assert!(!module.contains("error("));
    }

    #[test]
    fn compiles_route_request_context_into_request_helpers() {
        let module = compile_backend_ax_to_module(
            r#"
route POST "/api/session"
  data theme = request.cookies.theme
  data agent = request.headers.user_agent
  data body = request.body
  data title = request.form.title
  data slug = request.json.slug
  data token = Auth.bearer
  data session = Auth.session
  data signed = Auth.signedSession
  return json(theme)
"#,
        )
        .expect("source should compile");

        assert!(module.contains("request.cookie_value(\"theme\").unwrap_or_default()"));
        assert!(module.contains("request.header_value(\"user-agent\").unwrap_or_default()"));
        assert!(module.contains("request.body_text_lossy()"));
        assert!(module.contains("request.form_value(\"title\").unwrap_or_default()"));
        assert!(module.contains("request.json_field_string(\"slug\").unwrap_or_default()"));
        assert!(module.contains("AxAuth::bearer(request).unwrap_or_default()"));
        assert!(module.contains("AxAuth::session(request).unwrap_or_default()"));
        assert!(module
            .contains("AxAuth::signed_session(request, &runtime.env().secret(\"session_key\")?)"));
    }

    #[test]
    fn compiles_route_typed_input_into_request_coercion() {
        let module = compile_backend_ax_to_module(
            r#"
route POST "/api/posts"
  input:
    title: string
    count: i64
    featured?: bool = false

  return json(input.title)
"#,
        )
        .expect("source should compile");

        assert!(module.contains("pub struct RoutePostApiPostsInput"));
        assert!(module.contains("__ax_request_input_field(request, \"title\")"));
        assert!(module.contains("AxRuntimeError::invalid_input(\"title\")"));
        assert!(module.contains("parse::<i64>()"));
        assert!(module.contains("let input = RoutePostApiPostsInput"));
        assert!(module.contains("AxHttpResponse::json(200, &json!(&input.title))"));
    }

    #[test]
    fn compiles_optional_password_verification_with_typed_credential() {
        let source = r#"
type Credential {
  password_hash: String
}
query credential() -> Credential? {
  return db.credentials.first()
}
route POST "/login" {
  data account = credential()
  data verified = Password.verifyOptional("password", account?.password_hash)
  require verified
  require account
  return json(verified)
}
"#;
        let module = compile_backend_ax_to_module(source).unwrap();
        assert!(module.contains("AxPassword::verify_optional("));
        assert!(module.contains("account.as_ref().map(|record| record.password_hash.as_str())"));
        for invalid in [
            source.replace("account?.password_hash", "account.password_hash"),
            source.replace("account?.password_hash", "account?.missing"),
            source.replace("password_hash: String", "password_hash: Bool"),
            source.replace("data verified =", "require account\n  data verified ="),
        ] {
            assert!(matches!(
                compile_backend_ax_to_module(&invalid),
                Err(AxBackendCompileError::Codegen(
                    AxBackendCodegenError::InvalidOptionalPasswordVerifyArguments
                ))
            ));
        }
    }

    #[test]
    fn compiles_password_verification_in_request_data_bindings() {
        let module = compile_backend_ax_to_module(
            r#"
route POST "/login"
  data verified = Password.verify(request.form.password, request.form.hash)
  require verified
  return json(verified)
"#,
        )
        .unwrap();
        assert!(module.contains("axonyx_runtime::password::AxPassword::verify("));
        assert!(module.contains("password verification failed"));
        assert!(!module.contains("json!(&Password::verify("));
        assert!(compile_backend_ax_to_module(
            r#"
action Login {
  data verified = Password.verify("password", "hash")
  require verified
  return ok
}
"#
        )
        .unwrap()
        .contains("axonyx_runtime::password::AxPassword::verify("));

        assert!(matches!(
            compile_backend_ax_to_module(
                r#"
route POST "/login"
  data verified = Password.verify("only one")
  return json(verified)
"#
            ),
            Err(AxBackendCompileError::Codegen(
                AxBackendCodegenError::InvalidPasswordVerifyArguments
            ))
        ));

        assert!(matches!(
            compile_backend_ax_to_module(
                r#"
loader Login
  data verified = Password.verify("password", "hash")
  return verified
"#
            ),
            Err(AxBackendCompileError::Codegen(
                AxBackendCodegenError::PasswordVerifyOutsideRequestHandler { .. }
            ))
        ));
    }

    #[test]
    fn compiles_server_owned_uuid_and_rejects_invalid_calls() {
        let source = "route POST \"/register\"\n  data id = Uuid.new()\n  return json(id)\n";
        assert!(compile_backend_ax_to_module(source)
            .unwrap()
            .contains("json!(axonyx_runtime::new_uuid())"));
        let session = compile_backend_ax_to_module(&source.replace(
            "return json(id)",
            "Session.create(id, {})\n  return json(\"ok\")",
        ))
        .unwrap();
        assert!(session.contains("let __ax_session_subject = json!(&id)"));
        assert!(session.contains("__ax_session_subject.as_str()"));
        for invalid in [
            source.replace("Uuid.new()", "Uuid.new(\"caller-id\")"),
            "loader IDs\n  data id = Uuid.new()\n  return id\n".to_string(),
            "fn makeId() -> String {\n  data id = Uuid.new()\n  return id\n}\n".to_string(),
        ] {
            assert!(matches!(
                compile_backend_ax_to_module(&invalid),
                Err(AxBackendCompileError::Codegen(
                    AxBackendCodegenError::InvalidUuidNewCall
                ))
            ));
        }
    }

    #[test]
    fn compiles_password_hash_and_rejects_invalid_handler_shapes() {
        for source in [
            "route POST \"/register\"\n  data hash = Password.hash(request.form.password)\n  return json(\"ok\")\n",
            "action Register(password: String) {\n  data hash = Password.hash(input.password)\n  return json(\"ok\")\n}\n",
        ] {
            let module = compile_backend_ax_to_module(source).unwrap();
            assert!(module.contains("axonyx_runtime::password::AxPassword::hash("));
            assert!(module.contains("password hashing failed"));
            assert!(!module.contains("json!(&Password::hash("));
        }
        for args in ["", "\"one\", \"two\""] {
            let source = format!("route POST \"/register\"\n  data hash = Password.hash({args})\n  return json(\"ok\")\n");
            assert!(matches!(
                compile_backend_ax_to_module(&source),
                Err(AxBackendCompileError::Codegen(
                    AxBackendCodegenError::InvalidPasswordHashArguments
                ))
            ));
        }
        for source in [
            "loader Register\n  data hash = Password.hash(\"secret\")\n  return hash\n",
            "fn hashPassword(password: String) -> String {\n  data hash = Password.hash(password)\n  return hash\n}\n",
        ] {
            assert!(matches!(compile_backend_ax_to_module(source),
                Err(AxBackendCompileError::Codegen(AxBackendCodegenError::PasswordHashOutsideRequestHandler { .. }))));
        }
    }

    #[test]
    fn compiles_login_throttle_and_rejects_invalid_guard_shapes() {
        let action = compile_backend_ax_to_module(
            "action SignIn(email: String) {\n  before Login.throttle(input.email, 1, 60)\n  return ok\n}",
        )
        .unwrap();
        assert!(action.contains("std::sync::OnceLock"));
        assert!(action.contains("Too many requests."));
        assert!(action.contains("retryAfter"));
        let account_action = compile_backend_ax_to_module(
            "action SignIn(email: String) {\n  before Login.throttle(Login.accountKey(input.email), 5, 60)\n  before Login.throttle(\"login:global\", 60, 60)\n  return ok\n}",
        )
        .unwrap();
        assert!(
            account_action.contains("axonyx_runtime::login_throttle::account_key(&(input.email))")
        );
        assert_eq!(account_action.matches("static THROTTLE:").count(), 2);
        for source in [
            "query loadLogin() {\n  before Login.throttle(\"login\", 1, 60)\n  return \"ok\"\n}",
            "fn checkLogin() -> String {\n  before Login.throttle(\"login\", 1, 60)\n  return \"ok\"\n}",
        ] {
            assert!(compile_backend_ax_to_module(source).is_err());
        }
        let module = compile_backend_ax_to_module(
            r#"
route POST "/login" {
  before Login.throttle(request.form.email, 2, 60)
  return json("ok")
}
"#,
        )
        .unwrap();
        assert!(module.contains("std::sync::OnceLock"));
        assert!(module.contains("AxHttpResponse::json(429"));
        assert!(module.contains("Retry-After"));
        for hook in [
            "before Login.throttle",
            "after Login.throttle(request.form.email, 2, 60)",
            "before Login.throttle(request.form.email, 0, 60)",
            "before Login.throttle(request.form.email, 1001, 60)",
            "before Login.throttle(request.form.email, 2, 0)",
            "before Login.throttle(request.form.email, 2, 86401)",
            "before Login.throttle(request.form.email, 2, input.seconds)",
            "before Login.throttle(request.form.email, 2)",
            "before Login.throttle(request.form.email, 2, 60, 4)",
            "data value = 1\n  before Login.throttle(request.form.email, 2, 60)",
            "before Login.throttle(request.form.email, 2, 60)\n  before Login.throttle(request.form.email, 2, 60)",
        ] {
            let source = format!("route POST \"/login\" {{\n  {hook}\n  return json(\"ok\")\n}}");
            assert!(
                matches!(
                    compile_backend_ax_to_module(&source),
                    Err(AxBackendCompileError::Codegen(
                        AxBackendCodegenError::InvalidLoginThrottleHook
                    ))
                ),
                "{hook}"
            );
            let action = format!("action SignIn(email: String) {{\n  {hook}\n  return ok\n}}");
            assert!(matches!(
                compile_backend_ax_to_module(&action),
                Err(AxBackendCompileError::Codegen(
                    AxBackendCodegenError::InvalidLoginThrottleHook
                ))
            ), "action: {hook}");
        }
    }

    #[test]
    fn compiles_delete_where_into_runtime_delete_request() {
        let module = compile_backend_ax_to_module(
            r#"
action RemovePost
  input:
    id: i64

  delete "posts"
    where id = input.id

  return ok
"#,
        )
        .expect("source should compile");

        assert!(module.contains("runtime.delete(&AxDeleteRequest"));
        assert!(module.contains("filters: vec![AxQueryFilterRequest"));
        assert!(module.contains("field: \"id\".to_string()"));
    }

    #[test]
    fn generates_compiled_api_and_action_dispatchers() {
        let module = compile_backend_ax_to_module(
            r#"
route GET "/api/posts/:slug" -> String
  data slug = params.slug
  return json(slug)

action PublishPost(id: i64) {
  update posts
    status: "published"
    where id = input.id
  return ok
}

action Refresh {
  return ok
}
"#,
        )
        .expect("source should compile");

        assert!(module.contains("pub fn dispatch_api_route"));
        assert!(module.contains("validate_responses: bool"));
        assert!(module.contains("validate_api_response_bytes"));
        assert!(module.contains("__ax_api_contract_context()"));
        assert!(module.contains("__ax_route_params(\"/api/posts/:slug\""));
        assert!(
            module.contains("let context = __ax_loader_context(\"/api/posts/:slug\", request)?")
        );
        assert!(module.contains("pub fn dispatch_action"));
        assert!(module.contains("\"PublishPost\" =>"));
        assert!(module.contains("let input = ActionPublishPostInput"));
        assert!(module.contains("\"Refresh\" =>"));
        assert!(module.contains("action_refresh(runtime, storage, request).map(Some)"));
    }

    #[test]
    fn compiles_action_file_input_from_multipart_request() {
        let module = compile_backend_ax_to_module(
            r#"
action UploadImage(image: File) -> FileRef {
  data saved = Storage.save("media", input.image)
  return json(saved)
}
"#,
        )
        .expect("file action should compile");

        assert!(module.contains("pub image: AxIncomingFile"));
        assert!(module.contains("request.incoming_file(\"image\").cloned()"));
        assert!(module.contains("missing required file input `image`"));
        assert!(module.contains("storage.save_file(\"media\", &input.image)?"));
        assert!(module.contains(
            "pub fn dispatch_action(runtime: &impl AxBackendRuntime, storage: &impl AxFileStorage"
        ));
        assert!(!module.contains("storage_prelude"));
    }

    #[test]
    fn compiles_session_actions_into_server_only_cookie_output() {
        let module = compile_backend_ax_to_module(
            r#"action Login(userId: String) {
  Session.create(input.userId, { role: "editor" })
  return ok
}

action Logout() {
  Session.destroy()
  return ok
}"#,
        )
        .expect("session actions should compile");

        assert!(module.contains("runtime.create_session"));
        assert!(module.contains("Session.create data must be an object"));
        assert!(module.contains("runtime.destroy_session(request)?"));
        assert!(module.contains("__ax_cookies.push(__ax_session_cookie)"));
        assert!(!module.contains("\"cookies\":"));
    }
}
