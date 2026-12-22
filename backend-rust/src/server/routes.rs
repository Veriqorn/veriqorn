//! How a domain declares its routes.

use super::state::ServerState;
use axum::{
    Router,
    handler::Handler,
    http::{HeaderName, HeaderValue, Method, header::LINK},
    middleware::map_response,
    response::Response,
    routing::{MethodFilter, MethodRouter, on},
};

/// A router that remembers what was registered, so a test can compare it with
/// the route list in `route_list.rs`.
#[derive(Default)]
pub struct Routes {
    router: Router<ServerState>,
    registered: Vec<(Method, String)>,
}

macro_rules! method {
    ($name:ident, $method:ident) => {
        pub fn $name<H, T>(self, path: &str, handler: H) -> Self
        where
            H: Handler<T, ServerState>,
            T: 'static,
        {
            self.add(Method::$method, path, on(MethodFilter::$method, handler))
        }
    };
}

impl Routes {
    method!(get, GET);
    method!(post, POST);
    method!(put, PUT);
    method!(patch, PATCH);
    method!(delete, DELETE);

    /// Registers a WebSocket, which `route_list.rs` lists with the method `WS`.
    pub fn websocket<H, T>(self, path: &str, handler: H) -> Self
    where
        H: Handler<T, ServerState>,
        T: 'static,
    {
        let method = Method::from_bytes(b"WS").expect("a method name");
        self.add(method, path, on(MethodFilter::GET, handler))
    }

    /// Registers a method router that carries its own layers, for example a
    /// larger body limit: `post(import).layer(DefaultBodyLimit::max(…))`.
    ///
    /// Write paths in full, without a trailing slash, and name parameters as in
    /// `route_list.rs`.
    pub fn add(mut self, method: Method, path: &str, router: MethodRouter<ServerState>) -> Self {
        self.router = self.router.route(path, router);
        self.registered.push((method, path.to_owned()));
        self
    }

    /// Registers an old path of a route. The response names the canonical path.
    pub fn legacy<H, T>(
        self,
        method: Method,
        path: &str,
        canonical: &'static str,
        handler: H,
    ) -> Self
    where
        H: Handler<T, ServerState>,
        T: 'static,
    {
        let filter = MethodFilter::try_from(method.clone()).expect("a standard method");
        let router = on(filter, handler).route_layer(map_response(async move |response| {
            mark(response, canonical)
        }));
        self.add(method, path, router)
    }

    pub fn merge(mut self, other: Self) -> Self {
        self.router = self.router.merge(other.router);
        self.registered.extend(other.registered);
        self
    }

    pub fn into_router(self) -> Router<ServerState> {
        self.router
    }

    #[cfg(test)]
    pub fn registered(&self) -> &[(Method, String)] {
        &self.registered
    }
}

fn mark(mut response: Response, canonical: &str) -> Response {
    let headers = response.headers_mut();
    headers.insert("deprecation", HeaderValue::from_static("true"));
    for (name, value) in [
        (LINK, format!("<{canonical}>; rel=\"successor-version\"")),
        (
            HeaderName::from_static("x-veriqorn-canonical-route"),
            canonical.to_owned(),
        ),
    ] {
        if let Ok(value) = value.parse() {
            headers.insert(name, value);
        }
    }
    response
}
