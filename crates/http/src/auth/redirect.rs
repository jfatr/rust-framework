use super::INTENDED;
use crate::context::{Context, Internals};
use crate::http::Redirect;
use crate::routing::RouteHandler;
use crate::session::Session;
use crate::session::SessionInternals as _;
use crate::url::RouteParams;

impl Redirect {
    /// Redirects to the page a guest tried to visit before [`Authenticate`](super::Authenticate)
    /// sent them to log in. Without an intended page, it redirects to `fallback`'s route, with
    /// `parameters` given as [`route`](crate::url::route) takes them. The session forgets the
    /// intended page once a redirect uses it.
    ///
    /// ```no_run
    /// use laravel::http::Redirect;
    ///
    /// # mod dashboard { pub async fn show() {} }
    /// async fn login() -> Redirect {
    ///     // Log the user in...
    ///     Redirect::intended(dashboard::show, ())
    /// }
    /// ```
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    #[track_caller]
    pub fn intended<H, T>(fallback: H, parameters: impl RouteParams) -> Self
    where
        H: RouteHandler<T>,
    {
        Self::pull_intended("Redirect::intended()").unwrap_or_else(|| Self::route(fallback, parameters))
    }

    /// Like [`Self::intended`], with a fallback path or URL instead of a named handler.
    ///
    /// ```no_run
    /// use laravel::http::Redirect;
    ///
    /// let redirect = Redirect::intended_to("/dashboard");
    /// ```
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    #[track_caller]
    pub fn intended_to(fallback: impl Into<String>) -> Self {
        Self::pull_intended("Redirect::intended_to()").unwrap_or_else(|| Self::to(fallback))
    }

    #[track_caller]
    fn pull_intended(caller: &'static str) -> Option<Self> {
        Session::of(&Context::expect(caller))
            .and_then(|session| session.pull::<String>(INTENDED))
            .map(Self::to)
    }
}
