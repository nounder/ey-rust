use std::env;

use http_body_util::{BodyExt, Empty};
use hyper::{body::Bytes, Method, Request};
use hyper_tls::HttpsConnector;
use hyper_util::{
    client::legacy::Client,
    rt::TokioExecutor,
};
use native_tls::TlsConnector;
use tokio_native_tls::TlsConnector as TokioTlsConnector;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let args: Vec<String> = env::args().collect();

    if args.len() < 3 {
        eprintln!("Usage: ey <METHOD> <URL>");
        eprintln!("Example: ey GET https://httpbin.org/get");
        std::process::exit(1);
    }

    let method = args[1].to_uppercase();
    let url = &args[2];

    let method = match method.as_str() {
        "GET" => Method::GET,
        "POST" => Method::POST,
        "PUT" => Method::PUT,
        "DELETE" => Method::DELETE,
        "HEAD" => Method::HEAD,
        "OPTIONS" => Method::OPTIONS,
        "PATCH" => Method::PATCH,
        _ => {
            eprintln!("Unsupported method: {}", method);
            std::process::exit(1);
        }
    };

    let uri: hyper::Uri = url.parse()?;

    // Build TLS connector with ALPN for HTTP/2
    let tls = TlsConnector::builder()
        .request_alpns(&["h2", "http/1.1"])
        .build()?;
    let tls = TokioTlsConnector::from(tls);

    // Build HTTPS connector with custom TLS config
    let mut http = hyper_util::client::legacy::connect::HttpConnector::new();
    http.enforce_http(false);
    let https = HttpsConnector::from((http, tls));

    let client: Client<_, Empty<Bytes>> = Client::builder(TokioExecutor::new())
        .build(https);

    let req = Request::builder()
        .method(method)
        .uri(&uri)
        .header("User-Agent", "ey/0.1.0")
        .body(Empty::<Bytes>::new())?;

    let res = client.request(req).await?;

    // Print status line
    println!("HTTP/{:?} {} {}", res.version(), res.status().as_u16(), res.status().canonical_reason().unwrap_or(""));

    // Print headers
    for (name, value) in res.headers() {
        println!("{}: {}", name, value.to_str().unwrap_or("<binary>"));
    }

    println!();

    // Print body
    let body = res.into_body().collect().await?.to_bytes();
    let body_str = String::from_utf8_lossy(&body);
    print!("{}", body_str);

    Ok(())
}
