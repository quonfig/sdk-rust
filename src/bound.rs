//! A client bound to a context (plan section 5.5, Go `ContextBoundClient`).

use crate::client::Client;
use crate::context::Contexts;

/// A [`Client`] with a context that every read uses, under the per-call
/// tier of nothing and over the client's global context. Holds a `Client`
/// handle, so it keeps the client alive. Made by [`Client::with_context`].
///
/// ```no_run
/// # fn demo(client: &quonfig::Client) {
/// use quonfig::Contexts;
///
/// let user = client.with_context(Contexts::new().with("user", [("key", "u1")]));
/// let team = user.with_context(Contexts::new().with("team", [("key", "t1")]));
/// let on = team.is_enabled("new-checkout");
/// # }
/// ```
#[derive(Clone, Debug)]
pub struct BoundClient {
    pub(crate) client: Client,
    pub(crate) ctx: Contexts,
}

impl Client {
    /// A client that reads with `ctx` merged over the global context.
    pub fn with_context(&self, ctx: Contexts) -> BoundClient {
        BoundClient {
            client: self.clone(),
            ctx,
        }
    }
}

impl BoundClient {
    /// A client bound to this one's context with `ctx` merged over it
    /// (each named context in `ctx` replaces the bound one of that name).
    pub fn with_context(&self, ctx: Contexts) -> BoundClient {
        BoundClient {
            client: self.client.clone(),
            ctx: self.ctx.merge(&ctx),
        }
    }

    /// The client this is bound on.
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// The bound context.
    pub fn context(&self) -> &Contexts {
        &self.ctx
    }
}
