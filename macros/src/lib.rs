use proc_macro::{Delimiter, Group, TokenStream, TokenTree};

mod probe_dsl;
mod probe_hash;

const USAGE: &str = "compile_error!(\"usage: #[tracekit::profile] or #[tracekit::profile(sample_stacks(997), syscall_counts, report = \\\"out.html\\\", ...)] on a function with a body; each argument is a SessionBuilder method or report = <path>\");";

fn tokens(source: &str) -> TokenStream {
    source.parse().expect("valid tokens")
}

fn function_name(tokens: &[TokenTree]) -> Option<String> {
    tokens.windows(2).find_map(|pair| match pair {
        [TokenTree::Ident(keyword), TokenTree::Ident(name)] if keyword.to_string() == "fn" => {
            Some(name.to_string())
        }
        _ => None,
    })
}

struct Arguments {
    builder_calls: TokenStream,
    report_path: Option<TokenStream>,
}

fn is_report_assignment(argument: &[TokenTree]) -> bool {
    matches!(
        argument,
        [TokenTree::Ident(key), TokenTree::Punct(equals), _, ..]
            if key.to_string() == "report" && equals.as_char() == '='
    )
}

fn parse_arguments(arguments: TokenStream) -> Option<Arguments> {
    let arguments: Vec<TokenTree> = arguments.into_iter().collect();
    let mut calls = TokenStream::new();
    let mut report_path = None;
    for argument in
        arguments.split(|token| matches!(token, TokenTree::Punct(p) if p.as_char() == ','))
    {
        if is_report_assignment(argument) {
            report_path = Some(argument[2..].iter().cloned().collect());
            continue;
        }
        let has_parameters = match argument {
            [] => continue,
            [TokenTree::Ident(_)] => false,
            [TokenTree::Ident(_), TokenTree::Group(parameters)]
                if parameters.delimiter() == Delimiter::Parenthesis =>
            {
                true
            }
            _ => return None,
        };
        calls.extend(tokens("."));
        calls.extend(argument.iter().cloned());
        if !has_parameters {
            calls.extend(tokens("()"));
        }
    }
    Some(Arguments {
        builder_calls: calls,
        report_path,
    })
}

fn parenthesized(inner: TokenStream) -> TokenTree {
    TokenTree::Group(Group::new(Delimiter::Parenthesis, inner))
}

fn session_start(name: &str, arguments: Arguments) -> TokenStream {
    let test_name = format!(r#"concat!(module_path!(), "::{name}")"#);
    let mut statement = tokens("let _tracekit_profile = ::tracekit::TestProfile::");
    if arguments.builder_calls.is_empty() {
        statement.extend(tokens(&format!("start({test_name})")));
    } else {
        let mut parameters = tokens(&format!("{test_name}, ::tracekit::Session::builder()"));
        parameters.extend(arguments.builder_calls);
        statement.extend(tokens("start_with"));
        statement.extend([parenthesized(parameters)]);
    }
    if let Some(report_path) = arguments.report_path {
        statement.extend(tokens(".report_at"));
        statement.extend([parenthesized(report_path)]);
    }
    statement.extend(tokens(";"));
    statement
}

#[proc_macro_attribute]
pub fn profile(arguments: TokenStream, item: TokenStream) -> TokenStream {
    let mut item: Vec<TokenTree> = item.into_iter().collect();
    let name = function_name(&item);
    let body = item.pop().and_then(|last| match last {
        TokenTree::Group(group) if group.delimiter() == Delimiter::Brace => Some(group),
        _ => None,
    });
    let (Some(name), Some(body), Some(arguments)) = (name, body, parse_arguments(arguments)) else {
        return tokens(USAGE);
    };
    let mut profiled_body = session_start(&name, arguments);
    profiled_body.extend(body.stream());
    let mut profiled = Group::new(Delimiter::Brace, profiled_body);
    profiled.set_span(body.span());
    item.push(profiled.into());
    item.into_iter().collect()
}

fn compile_error(message: &str) -> TokenStream {
    tokens(&format!("compile_error!({message:?})"))
}

#[proc_macro]
pub fn probes(probes: TokenStream) -> TokenStream {
    let hash = probe_hash::probe_set_hash(&probes.to_string());
    match probe_dsl::parse(probes) {
        Ok(clauses) => tokens(&format!(
            "::tracekit::__probe_set!(\"/tracekit-probes-{hash:016x}.o\", {})",
            probe_dsl::description(&clauses)
        )),
        Err(message) => compile_error(&message),
    }
}

#[proc_macro]
pub fn probes_kernel(probes: TokenStream) -> TokenStream {
    match probe_dsl::parse(probes) {
        Ok(clauses) => tokens(&probe_dsl::kernel_code(&clauses)),
        Err(message) => compile_error(&message),
    }
}
