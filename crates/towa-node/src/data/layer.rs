//! The tower layer that admits data plane calls from their headers: the token is checked and
//! the call counted against the token's machine before tonic reads any message. A call
//! without a good token, or over its machine's bound, is refused at once; nothing it sends is
//! read, and it holds nothing of the node's.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use tonic::codegen::http;
use towa_node_proto::data_token::Op;
use towa_node_proto::v1::data_server::SERVICE_NAME;

use super::admit::{Admission, Pool};

/// What a data plane method needs: its op, and the bound it counts against. None for a path
/// that is not a data plane method (the node protocol, a method this version does not know).
pub(super) fn method_of(path: &str) -> Option<(Op, Pool)> {
    let method = path
        .strip_prefix('/')?
        .strip_prefix(SERVICE_NAME)?
        .strip_prefix('/')?;
    Some(match method {
        "Exec" | "ListExecs" => (Op::Exec, Pool::Streams),
        "ReadFile" | "WriteFile" | "StatFile" => (Op::Files, Pool::Streams),
        "ConnectPort" => (Op::Port, Pool::Ports),
        _ => return None,
    })
}

#[derive(Clone)]
pub struct AdmitLayer {
    admission: Admission,
}

impl AdmitLayer {
    pub(super) fn new(admission: Admission) -> Self {
        AdmitLayer { admission }
    }
}

impl<S> tower::Layer<S> for AdmitLayer {
    type Service = Admit<S>;
    fn layer(&self, inner: S) -> Admit<S> {
        Admit {
            inner,
            admission: self.admission.clone(),
        }
    }
}

#[derive(Clone)]
pub struct Admit<S> {
    inner: S,
    admission: Admission,
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

impl<S, B> tower::Service<http::Request<B>> for Admit<S>
where
    S: tower::Service<http::Request<B>>,
    S::Error: Into<BoxError>,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<S::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    /// A refused call does not reach the inner service, which was made ready for it: tonic's
    /// routes are always ready and hold nothing for a call that does not come.
    fn call(&mut self, mut req: http::Request<B>) -> Self::Future {
        if let Some((op, pool)) = method_of(req.uri().path()) {
            let header = req
                .headers()
                .get("authorization")
                .and_then(|v| v.to_str().ok());
            match self.admission.admit(header, op, pool) {
                Ok(admitted) => {
                    req.extensions_mut().insert(admitted);
                }
                // tonic turns a boxed Status back into the call's status.
                Err(s) => return Box::pin(async move { Err(Box::new(s) as BoxError) }),
            }
        }
        let fut = self.inner.call(req);
        Box::pin(async move { fut.await.map_err(Into::into) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_methods_have_their_op_and_bound() {
        let p = |m: &str| method_of(&format!("/towa.node.v1.Data/{m}"));
        assert_eq!(p("Exec"), Some((Op::Exec, Pool::Streams)));
        assert_eq!(p("ListExecs"), Some((Op::Exec, Pool::Streams)));
        assert_eq!(p("StatFile"), Some((Op::Files, Pool::Streams)));
        assert_eq!(p("ConnectPort"), Some((Op::Port, Pool::Ports)));
        assert_eq!(p("SomethingNew"), None);
        assert_eq!(method_of("/towa.node.v1.Node/GetState"), None);
        assert_eq!(method_of("/towa.node.v1.DataX/StatFile"), None);
    }
}
