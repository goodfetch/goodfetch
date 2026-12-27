//! A Hook's request metadata (ADR 0104). The examples use the public
//! receiver of each Hook, including its blocking twin.

macro_rules! hook_example {
    ($sdk:literal, $context:ident, $name:literal, $result:literal, $body:literal) => {
        concat!(
            "use ",
            $sdk,
            "::",
            stringify!($context),
            ";\n\n",
            "fn ",
            $name,
            "(ctx: &",
            stringify!($context),
            "<String>) -> ",
            $result,
            " {\n    ",
            $body,
            "\n}"
        )
    };
    ($sdk:literal, $context:ident, id) => {
        hook_example!(
            $sdk,
            $context,
            "attempt_key",
            "(&str, u32)",
            "(ctx.id(), ctx.attempt())"
        )
    };
    ($sdk:literal, $context:ident, url) => {
        hook_example!(
            $sdk,
            $context,
            "uses_https",
            "bool",
            r#"ctx.url().starts_with("https://")"#
        )
    };
    ($sdk:literal, $context:ident, label) => {
        hook_example!(
            $sdk,
            $context,
            "is_book",
            "bool",
            r#"ctx.label() == "book""#
        )
    };
    ($sdk:literal, BeforeRecordCommitContext, payload) => {
        hook_example!(
            $sdk,
            BeforeRecordCommitContext,
            "shelf",
            "Option<&str>",
            r#"ctx.payload().get("shelf")?.as_str()"#
        )
    };
    ($sdk:literal, $context:ident, payload) => {
        hook_example!($sdk, $context, "shelf", "&str", "ctx.payload().as_str()")
    };
    ($sdk:literal, $context:ident, depth) => {
        hook_example!($sdk, $context, "is_seed", "bool", "ctx.depth() == 0")
    };
    ($sdk:literal, $context:ident, attempt) => {
        hook_example!(
            $sdk,
            $context,
            "is_first_attempt",
            "bool",
            "ctx.attempt() == 1"
        )
    };
    ($sdk:literal, $context:ident, run, $handle:literal) => {
        concat!(
            "use ",
            $sdk,
            "::{",
            stringify!($context),
            ", AttemptRun};\n\n",
            "fn attempt_run(ctx: &",
            stringify!($context),
            "<String>) -> ",
            $handle,
            " {\n    ctx.run()\n}"
        )
    };
}
pub(crate) use hook_example;

// Hook metadata stays available as inherent methods without a trait import (ADR 0104).
macro_rules! impl_hook_metadata {
    ($context:ident, $payload:ty) => {
        /// The connection this call came on, for blocking Hook execution.
        pub(crate) fn connection(&self) -> &ClientConnection {
            &self.base.connection
        }

        /// The crawl request's ID within its Run.
        ///
        /// ```no_run
        #[doc = hook_example!("goodfetch_foxhound", $context, id)]
        /// ```
        pub fn id(&self) -> &str {
            &self.base.params.crawl_request.id
        }

        /// The request's current URL.
        ///
        /// ```no_run
        #[doc = hook_example!("goodfetch_foxhound", $context, url)]
        /// ```
        pub fn url(&self) -> &str {
            &self.base.params.crawl_request.url
        }

        /// The request's Label name.
        ///
        /// ```no_run
        #[doc = hook_example!("goodfetch_foxhound", $context, label)]
        /// ```
        pub fn label(&self) -> &str {
            &self.base.params.crawl_request.label
        }

        /// The request's Payload, as JSON for a Record Hook.
        ///
        /// ```no_run
        #[doc = hook_example!("goodfetch_foxhound", $context, payload)]
        /// ```
        pub fn payload(&self) -> &$payload {
            &self.payload
        }

        /// The request's crawl depth (`0` for a seed).
        ///
        /// ```no_run
        #[doc = hook_example!("goodfetch_foxhound", $context, depth)]
        /// ```
        pub fn depth(&self) -> u32 {
            self.base.params.crawl_request.depth
        }

        /// Which attempt this is, from `1`.
        ///
        /// ```no_run
        #[doc = hook_example!("goodfetch_foxhound", $context, attempt)]
        /// ```
        pub fn attempt(&self) -> u32 {
            self.base.params.attempt
        }

        /// The crawl's Run bound to this attempt.
        ///
        /// ```no_run
        #[doc = hook_example!("goodfetch_foxhound", $context, run, "&AttemptRun")]
        /// ```
        pub fn run(&self) -> &AttemptRun {
            &self.base.run
        }
    };
}
pub(super) use impl_hook_metadata;
