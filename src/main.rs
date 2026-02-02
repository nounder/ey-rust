use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use clap::Parser;
use http_body_util::{BodyExt, Empty, Full};
use hyper::{body::Bytes, header, Method, Request, StatusCode};
use hyper_tls::HttpsConnector;
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use native_tls::TlsConnector;
use serde_json::{Map, Value};
use tokio_native_tls::TlsConnector as TokioTlsConnector;

#[derive(Parser)]
#[command(name = "ey", version, about = "Modern, user-friendly HTTP client")]
#[command(override_usage = "ey [OPTIONS] [METHOD] URL [REQUEST_ITEM ...]")]
struct Args {
    /// [METHOD] URL [REQUEST_ITEM ...]
    #[arg(trailing_var_arg = true)]
    positional: Vec<String>,

    /// Send as JSON (default)
    #[arg(short = 'j', long)]
    json: bool,

    /// Send as form data
    #[arg(short = 'f', long)]
    form: bool,

    /// Print only response headers
    #[arg(short = 'H', long = "headers")]
    headers_only: bool,

    /// Print only response body
    #[arg(short = 'b', long)]
    body: bool,

    /// Verbose: print request and response
    #[arg(short = 'v', long)]
    verbose: bool,

    /// Control output: H=request headers, B=request body, h=response headers, b=response body
    #[arg(short = 'p', long)]
    print: Option<String>,

    /// Authentication (user:password or token)
    #[arg(short = 'a', long)]
    auth: Option<String>,

    /// Authentication type: basic, bearer
    #[arg(short = 'A', long, default_value = "basic")]
    auth_type: String,

    /// Follow redirects
    #[arg(short = 'F', long)]
    follow: bool,

    /// Max redirects to follow
    #[arg(long, default_value = "30")]
    max_redirects: u32,

    /// Request timeout in seconds
    #[arg(long)]
    timeout: Option<u64>,

    /// SSL verification: "yes" or "no"
    #[arg(long, default_value = "yes")]
    verify: String,

    /// Offline mode: build and print request without sending
    #[arg(long)]
    offline: bool,
}

fn is_http_method(s: &str) -> bool {
    matches!(
        s.to_uppercase().as_str(),
        "GET" | "POST" | "PUT" | "DELETE" | "HEAD" | "OPTIONS" | "PATCH" | "TRACE" | "CONNECT"
    )
}


#[derive(Debug, Clone)]
struct ParsedRequest {
    headers: Vec<(String, String)>,
    query_params: Vec<(String, String)>,
    data_fields: Vec<(String, Value)>,
}

fn parse_request_items(items: &[String]) -> ParsedRequest {
    let mut headers = Vec::new();
    let mut query_params = Vec::new();
    let mut data_fields = Vec::new();

    for item in items {
        // Order matters: check longer separators first
        if let Some(pos) = item.find(":=") {
            // Raw JSON value
            let key = &item[..pos];
            let value = &item[pos + 2..];
            if let Ok(json_value) = serde_json::from_str(value) {
                data_fields.push((key.to_string(), json_value));
            } else {
                // Treat as raw string if not valid JSON
                data_fields.push((key.to_string(), Value::String(value.to_string())));
            }
        } else if let Some(pos) = item.find("==") {
            // Query parameter
            let key = &item[..pos];
            let value = &item[pos + 2..];
            query_params.push((key.to_string(), value.to_string()));
        } else if let Some(pos) = item.find('=') {
            // Data field (string)
            let key = &item[..pos];
            let value = &item[pos + 1..];
            data_fields.push((key.to_string(), Value::String(value.to_string())));
        } else if let Some(pos) = item.find(':') {
            // Header - but check it's not a URL scheme
            let before_colon = &item[..pos];
            if !before_colon.eq_ignore_ascii_case("http")
                && !before_colon.eq_ignore_ascii_case("https")
            {
                let key = before_colon;
                let value = &item[pos + 1..];
                headers.push((key.to_string(), value.to_string()));
            }
        }
    }

    ParsedRequest {
        headers,
        query_params,
        data_fields,
    }
}

fn expand_url(url: &str) -> String {
    let url = url.trim();

    // :3000 or :/path -> localhost
    if url.starts_with(':') {
        if url.len() > 1 && url.chars().nth(1).unwrap().is_ascii_digit() {
            return format!("http://localhost{}", url);
        } else if url.starts_with(":/") {
            return format!("http://localhost{}", &url[1..]);
        }
    }

    // Add scheme if missing
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return format!("https://{}", url);
    }

    url.to_string()
}

fn append_query_params(url: &str, params: &[(String, String)]) -> String {
    if params.is_empty() {
        return url.to_string();
    }

    let query_string: String = params
        .iter()
        .map(|(k, v)| format!("{}={}", urlencoded(k), urlencoded(v)))
        .collect::<Vec<_>>()
        .join("&");

    if url.contains('?') {
        format!("{}&{}", url, query_string)
    } else {
        format!("{}?{}", url, query_string)
    }
}

fn urlencoded(s: &str) -> String {
    let mut result = String::new();
    for c in s.chars() {
        match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' | '~' => result.push(c),
            ' ' => result.push('+'),
            _ => {
                for byte in c.to_string().as_bytes() {
                    result.push_str(&format!("%{:02X}", byte));
                }
            }
        }
    }
    result
}

fn build_json_body(data_fields: &[(String, Value)]) -> Option<String> {
    if data_fields.is_empty() {
        return None;
    }

    let mut map = Map::new();
    for (key, value) in data_fields {
        map.insert(key.clone(), value.clone());
    }
    Some(serde_json::to_string(&Value::Object(map)).unwrap())
}

fn build_form_body(data_fields: &[(String, Value)]) -> Option<String> {
    if data_fields.is_empty() {
        return None;
    }

    let encoded: Vec<String> = data_fields
        .iter()
        .map(|(k, v)| {
            let value_str = match v {
                Value::String(s) => s.clone(),
                _ => v.to_string(),
            };
            format!("{}={}", urlencoded(k), urlencoded(&value_str))
        })
        .collect();

    Some(encoded.join("&"))
}

fn format_json(s: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(s) {
        serde_json::to_string_pretty(&value).unwrap_or_else(|_| s.to_string())
    } else {
        s.to_string()
    }
}

#[derive(Debug, Clone, Copy)]
struct PrintOptions {
    request_headers: bool,
    request_body: bool,
    response_headers: bool,
    response_body: bool,
}

impl PrintOptions {
    fn from_args(args: &Args) -> Self {
        if let Some(ref p) = args.print {
            return Self {
                request_headers: p.contains('H'),
                request_body: p.contains('B'),
                response_headers: p.contains('h'),
                response_body: p.contains('b'),
            };
        }

        if args.verbose {
            return Self {
                request_headers: true,
                request_body: true,
                response_headers: true,
                response_body: true,
            };
        }

        if args.headers_only {
            return Self {
                request_headers: false,
                request_body: false,
                response_headers: true,
                response_body: false,
            };
        }

        if args.body {
            return Self {
                request_headers: false,
                request_body: false,
                response_headers: false,
                response_body: true,
            };
        }

        // Default: response headers and body
        Self {
            request_headers: false,
            request_body: false,
            response_headers: true,
            response_body: true,
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let args = Args::parse();

    // Parse positional arguments: [METHOD] URL [REQUEST_ITEM ...]
    let positional = &args.positional;
    if positional.is_empty() {
        eprintln!("usage: ey [OPTIONS] [METHOD] URL [REQUEST_ITEM ...]");
        eprintln!();
        eprintln!("error: URL is required");
        eprintln!();
        eprintln!("for more information: run 'ey --help'");
        std::process::exit(1);
    }

    let (method_str, url_str, items) = if positional.len() >= 2 && is_http_method(&positional[0]) {
        // First arg is method, second is URL, rest are items
        (
            positional[0].to_uppercase(),
            positional[1].clone(),
            positional[2..].to_vec(),
        )
    } else if positional.len() == 1 && is_http_method(&positional[0]) {
        // Only a method provided, no URL
        eprintln!("usage: ey [OPTIONS] [METHOD] URL [REQUEST_ITEM ...]");
        eprintln!();
        eprintln!("error: URL is required");
        eprintln!();
        eprintln!("for more information: run 'ey --help'");
        std::process::exit(1);
    } else {
        // First arg is URL, rest are items
        (String::new(), positional[0].clone(), positional[1..].to_vec())
    };

    // Parse request items
    let parsed = parse_request_items(&items);

    // Determine method: if data present and method not specified, use POST
    let method_str = if method_str.is_empty() {
        if parsed.data_fields.is_empty() {
            "GET".to_string()
        } else {
            "POST".to_string()
        }
    } else {
        method_str
    };

    let method: Method = method_str.parse()?;

    // Expand and build URL
    let url = expand_url(&url_str);
    let url = append_query_params(&url, &parsed.query_params);

    // Build body
    let is_form = args.form;
    let body_content = if is_form {
        build_form_body(&parsed.data_fields)
    } else {
        build_json_body(&parsed.data_fields)
    };

    // Print options
    let print_opts = PrintOptions::from_args(&args);

    // Build TLS connector
    let verify_ssl = args.verify.to_lowercase() != "no" && args.verify.to_lowercase() != "false";

    let mut tls_builder = TlsConnector::builder();
    tls_builder.danger_accept_invalid_certs(!verify_ssl);
    tls_builder.request_alpns(&["h2", "http/1.1"]);
    let tls = tls_builder.build()?;
    let tls = TokioTlsConnector::from(tls);

    let mut http = hyper_util::client::legacy::connect::HttpConnector::new();
    http.enforce_http(false);
    let https = HttpsConnector::from((http, tls));

    let client = Client::builder(TokioExecutor::new()).build(https);

    // Build request
    let uri: hyper::Uri = url.parse()?;

    let mut req_builder = Request::builder().method(method.clone()).uri(&uri);

    // Add User-Agent
    req_builder = req_builder.header(header::USER_AGENT, "ey/0.1.0");

    // Add Content-Type if body present
    if body_content.is_some() {
        if is_form {
            req_builder =
                req_builder.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        } else {
            req_builder = req_builder.header(header::CONTENT_TYPE, "application/json");
            req_builder = req_builder.header(header::ACCEPT, "application/json, */*;q=0.5");
        }
    }

    // Add auth header
    if let Some(ref auth) = args.auth {
        let auth_header = match args.auth_type.to_lowercase().as_str() {
            "bearer" => format!("Bearer {}", auth),
            _ => {
                // Basic auth
                let encoded = BASE64.encode(auth.as_bytes());
                format!("Basic {}", encoded)
            }
        };
        req_builder = req_builder.header(header::AUTHORIZATION, auth_header);
    }

    // Add custom headers
    for (name, value) in &parsed.headers {
        req_builder = req_builder.header(name.as_str(), value.as_str());
    }

    // Print request if verbose/offline
    if print_opts.request_headers || args.offline {
        println!("{} {} HTTP/1.1", method, uri.path_and_query().map(|p| p.as_str()).unwrap_or("/"));
        println!("Host: {}", uri.host().unwrap_or(""));

        // Collect headers for display
        let temp_req = req_builder
            .body(Empty::<Bytes>::new())
            .expect("failed to build temp request");
        for (name, value) in temp_req.headers() {
            println!("{}: {}", name, value.to_str().unwrap_or("<binary>"));
        }

        // Rebuild the builder since we consumed it
        req_builder = Request::builder().method(method.clone()).uri(&uri);
        req_builder = req_builder.header(header::USER_AGENT, "ey/0.1.0");
        if body_content.is_some() {
            if is_form {
                req_builder =
                    req_builder.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
            } else {
                req_builder = req_builder.header(header::CONTENT_TYPE, "application/json");
                req_builder = req_builder.header(header::ACCEPT, "application/json, */*;q=0.5");
            }
        }
        if let Some(ref auth) = args.auth {
            let auth_header = match args.auth_type.to_lowercase().as_str() {
                "bearer" => format!("Bearer {}", auth),
                _ => {
                    let encoded = BASE64.encode(auth.as_bytes());
                    format!("Basic {}", encoded)
                }
            };
            req_builder = req_builder.header(header::AUTHORIZATION, auth_header);
        }
        for (name, value) in &parsed.headers {
            req_builder = req_builder.header(name.as_str(), value.as_str());
        }

        println!();
    }

    if print_opts.request_body {
        if let Some(ref body) = body_content {
            if !is_form {
                println!("{}", format_json(body));
            } else {
                println!("{}", body);
            }
            println!();
        }
    }

    if args.offline {
        return Ok(());
    }

    // Send request with optional redirect following
    let mut current_uri = uri;
    let mut redirects = 0;

    loop {
        let req = if let Some(ref body) = body_content {
            req_builder
                .body(Full::new(Bytes::from(body.clone())))
                .expect("failed to build request")
        } else {
            // Convert Empty body request to Full body type for consistency
            let empty_req = req_builder
                .body(Empty::<Bytes>::new())
                .expect("failed to build request");

            // Re-create with Full<Bytes> body type
            let (parts, _) = empty_req.into_parts();
            Request::from_parts(parts, Full::new(Bytes::new()))
        };

        let res = if let Some(timeout_secs) = args.timeout {
            tokio::time::timeout(Duration::from_secs(timeout_secs), client.request(req)).await??
        } else {
            client.request(req).await?
        };

        // Check for redirect
        let is_redirect = matches!(
            res.status(),
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        );

        if is_redirect && args.follow && redirects < args.max_redirects {
            if let Some(location) = res.headers().get(header::LOCATION) {
                let location_str = location.to_str()?;
                let new_uri: hyper::Uri = if location_str.starts_with('/') {
                    // Relative redirect
                    format!(
                        "{}://{}{}",
                        current_uri.scheme_str().unwrap_or("https"),
                        current_uri.host().unwrap_or(""),
                        location_str
                    )
                    .parse()?
                } else {
                    location_str.parse()?
                };

                current_uri = new_uri.clone();
                redirects += 1;

                // Rebuild request for redirect
                req_builder = Request::builder()
                    .method(if res.status() == StatusCode::SEE_OTHER {
                        Method::GET
                    } else {
                        method.clone()
                    })
                    .uri(&current_uri);
                req_builder = req_builder.header(header::USER_AGENT, "ey/0.1.0");

                // Don't send body on redirect to GET
                if res.status() != StatusCode::SEE_OTHER && body_content.is_some() {
                    if is_form {
                        req_builder = req_builder
                            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
                    } else {
                        req_builder = req_builder.header(header::CONTENT_TYPE, "application/json");
                        req_builder =
                            req_builder.header(header::ACCEPT, "application/json, */*;q=0.5");
                    }
                }

                continue;
            }
        }

        // Print response
        if print_opts.response_headers {
            let version = match res.version() {
                hyper::Version::HTTP_09 => "HTTP/0.9",
                hyper::Version::HTTP_10 => "HTTP/1.0",
                hyper::Version::HTTP_11 => "HTTP/1.1",
                hyper::Version::HTTP_2 => "HTTP/2",
                hyper::Version::HTTP_3 => "HTTP/3",
                _ => "HTTP/?",
            };
            println!(
                "{} {} {}",
                version,
                res.status().as_u16(),
                res.status().canonical_reason().unwrap_or("")
            );
            for (name, value) in res.headers() {
                println!("{}: {}", name, value.to_str().unwrap_or("<binary>"));
            }
            if print_opts.response_body {
                println!();
            }
        }

        if print_opts.response_body {
            let content_type = res
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();

            let body = res.into_body().collect().await?.to_bytes();
            let body_str = String::from_utf8_lossy(&body);

            if content_type.contains("application/json") {
                print!("{}", format_json(&body_str));
            } else {
                print!("{}", body_str);
            }
        }

        break;
    }

    Ok(())
}
