//! Handlers for Playwright's one-round-trip locator getters, state questions,
//! and `all*` reads (ADRs 0085, 0121, and 0140; ticket #3281): `text_content`,
//! `inner_text`, `inner_html`, `input_value`, `get_attribute`, `bounding_box`,
//! `is_enabled`, `is_disabled`, `is_checked`, `is_editable`,
//! `all_text_contents`, and `all_inner_texts`.

use goodfetch_engine::mask::Scope;
use goodfetch_engine::{CallContext, CallError, Contribution, Handler};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::locator_reads::{
    LOCATOR_ALL_INNER_TEXTS, LOCATOR_ALL_TEXT_CONTENTS, LOCATOR_BOUNDING_BOX,
    LOCATOR_GET_ATTRIBUTE, LOCATOR_INNER_HTML, LOCATOR_INNER_TEXT, LOCATOR_INPUT_VALUE,
    LOCATOR_IS_CHECKED, LOCATOR_IS_DISABLED, LOCATOR_IS_EDITABLE, LOCATOR_IS_ENABLED,
    LOCATOR_TEXT_CONTENT, LocatorAttributeParams, LocatorBoundingBox, LocatorOptionalString,
    LocatorString, LocatorStrings,
};
use goodfetch_protocol::page::{Locator, LocatorBool, LocatorQueryParams};

use super::{Pages, in_call};
use crate::guard::reads::{self, MultiReadKind, ReadValue, SingleReadKind, SingleReadRequest};
use crate::locator::LocatorRef;
use crate::sessions::PageEvent;

/// Registers all 12 locator getter, state question, and `all*` read handlers.
#[expect(
    clippy::too_many_lines,
    reason = "registers all 12 locator read handlers in one cohesive registration function"
)]
pub(super) fn with_locator_read_handlers(
    contribution: Contribution,
    pages: &Pages,
) -> Contribution {
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_TEXT_CONTENT,
            move |params: LocatorQueryParams, context: CallContext| {
                let pages = pages.clone();
                in_call((LOCATOR_TEXT_CONTENT.name, context.form()), async move {
                    pages
                        .read_optional_string(
                            LOCATOR_TEXT_CONTENT.name,
                            params.locator,
                            SingleReadKind::TextContent,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_INNER_TEXT,
            move |params: LocatorQueryParams, context: CallContext| {
                let pages = pages.clone();
                in_call((LOCATOR_INNER_TEXT.name, context.form()), async move {
                    pages
                        .read_string(
                            LOCATOR_INNER_TEXT.name,
                            params.locator,
                            SingleReadKind::InnerText,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_INNER_HTML,
            move |params: LocatorQueryParams, context: CallContext| {
                let pages = pages.clone();
                in_call((LOCATOR_INNER_HTML.name, context.form()), async move {
                    pages
                        .read_string(
                            LOCATOR_INNER_HTML.name,
                            params.locator,
                            SingleReadKind::InnerHtml,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_INPUT_VALUE,
            move |params: LocatorQueryParams, context: CallContext| {
                let pages = pages.clone();
                in_call((LOCATOR_INPUT_VALUE.name, context.form()), async move {
                    pages
                        .read_string(
                            LOCATOR_INPUT_VALUE.name,
                            params.locator,
                            SingleReadKind::InputValue,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_GET_ATTRIBUTE,
            move |params: LocatorAttributeParams, context: CallContext| {
                let pages = pages.clone();
                in_call((LOCATOR_GET_ATTRIBUTE.name, context.form()), async move {
                    pages
                        .read_optional_string(
                            LOCATOR_GET_ATTRIBUTE.name,
                            params.locator,
                            SingleReadKind::GetAttribute(&params.name),
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_BOUNDING_BOX,
            move |params: LocatorQueryParams, context: CallContext| {
                let pages = pages.clone();
                in_call((LOCATOR_BOUNDING_BOX.name, context.form()), async move {
                    pages.read_bounding_box(params.locator, &context).await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_IS_ENABLED,
            move |params: LocatorQueryParams, context: CallContext| {
                let pages = pages.clone();
                in_call((LOCATOR_IS_ENABLED.name, context.form()), async move {
                    pages
                        .read_bool(
                            LOCATOR_IS_ENABLED.name,
                            params.locator,
                            SingleReadKind::IsEnabled,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_IS_DISABLED,
            move |params: LocatorQueryParams, context: CallContext| {
                let pages = pages.clone();
                in_call((LOCATOR_IS_DISABLED.name, context.form()), async move {
                    pages
                        .read_bool(
                            LOCATOR_IS_DISABLED.name,
                            params.locator,
                            SingleReadKind::IsDisabled,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_IS_CHECKED,
            move |params: LocatorQueryParams, context: CallContext| {
                let pages = pages.clone();
                in_call((LOCATOR_IS_CHECKED.name, context.form()), async move {
                    pages
                        .read_bool(
                            LOCATOR_IS_CHECKED.name,
                            params.locator,
                            SingleReadKind::IsChecked,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_IS_EDITABLE,
            move |params: LocatorQueryParams, context: CallContext| {
                let pages = pages.clone();
                in_call((LOCATOR_IS_EDITABLE.name, context.form()), async move {
                    pages
                        .read_bool(
                            LOCATOR_IS_EDITABLE.name,
                            params.locator,
                            SingleReadKind::IsEditable,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_ALL_TEXT_CONTENTS,
            move |params: LocatorQueryParams, context: CallContext| {
                let pages = pages.clone();
                in_call(
                    (LOCATOR_ALL_TEXT_CONTENTS.name, context.form()),
                    async move {
                        pages
                            .read_all_strings(
                                LOCATOR_ALL_TEXT_CONTENTS.name,
                                params.locator,
                                MultiReadKind::AllTextContents,
                                &context,
                            )
                            .await
                    },
                )
            },
        ))
    };
    let pages = pages.clone();
    contribution.with_handler(Handler::new(
        &LOCATOR_ALL_INNER_TEXTS,
        move |params: LocatorQueryParams, context: CallContext| {
            let pages = pages.clone();
            in_call((LOCATOR_ALL_INNER_TEXTS.name, context.form()), async move {
                pages
                    .read_all_strings(
                        LOCATOR_ALL_INNER_TEXTS.name,
                        params.locator,
                        MultiReadKind::AllInnerTexts,
                        &context,
                    )
                    .await
            })
        },
    ))
}

impl Pages {
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %locator.page_id.0, operation = operation, run_id = tracing::field::Empty))]
    async fn read_one_raw(
        &self,
        operation: &'static str,
        locator: Locator,
        kind: SingleReadKind<'_>,
        context: &CallContext,
    ) -> Result<(ReadValue, crate::sessions::OpenPage), CallError> {
        let (page, spent) = self
            .open(
                &locator.page_id,
                |page| Ok(Some(page.driver.action_deadline().clone())),
                Some(context),
            )
            .await?;
        tracing::Span::current().record("run_id", page.run.identity.id().as_str());
        let deadline = page.driver.action_deadline().clone();
        let masks = page.run.keys.secrets().mask().masks();
        let value = page
            .life
            .call(
                PageEvent::read(context.acts_for_model()),
                Box::pin(reads::read_one(SingleReadRequest {
                    owner: &page.owner,
                    operation,
                    locator: LocatorRef::of(&locator),
                    test_id_attribute: &page.test_id_attribute,
                    form: context.form(),
                    kind,
                    deadline: &deadline,
                    spent,
                    clock: &page.clock,
                    progress: &page.run.progress,
                    masks,
                })),
            )
            .await?;
        Ok((value, page))
    }

    async fn read_string(
        &self,
        operation: &'static str,
        locator: Locator,
        kind: SingleReadKind<'_>,
        context: &CallContext,
    ) -> Result<LocatorString, CallError> {
        let (value, page) = self.read_one_raw(operation, locator, kind, context).await?;
        let ReadValue::String(raw) = value else {
            return Err(wrong_read_value(operation));
        };
        let masks = page.run.keys.secrets().mask().masks();
        Ok(LocatorString {
            value: masks.apply(&raw, Scope::Returned).into_owned(),
        })
    }

    async fn read_optional_string(
        &self,
        operation: &'static str,
        locator: Locator,
        kind: SingleReadKind<'_>,
        context: &CallContext,
    ) -> Result<LocatorOptionalString, CallError> {
        let (value, page) = self.read_one_raw(operation, locator, kind, context).await?;
        let ReadValue::OptionalString(raw) = value else {
            return Err(wrong_read_value(operation));
        };
        let masks = page.run.keys.secrets().mask().masks();
        Ok(LocatorOptionalString {
            value: raw.map(|text| masks.apply(&text, Scope::Returned).into_owned()),
        })
    }

    async fn read_bounding_box(
        &self,
        locator: Locator,
        context: &CallContext,
    ) -> Result<LocatorBoundingBox, CallError> {
        let (value, _) = self
            .read_one_raw(
                LOCATOR_BOUNDING_BOX.name,
                locator,
                SingleReadKind::BoundingBox,
                context,
            )
            .await?;
        let ReadValue::BoundingBox(value) = value else {
            return Err(wrong_read_value(LOCATOR_BOUNDING_BOX.name));
        };
        Ok(LocatorBoundingBox { value })
    }

    async fn read_bool(
        &self,
        operation: &'static str,
        locator: Locator,
        kind: SingleReadKind<'_>,
        context: &CallContext,
    ) -> Result<LocatorBool, CallError> {
        let (value, _) = self.read_one_raw(operation, locator, kind, context).await?;
        let ReadValue::Bool(value) = value else {
            return Err(wrong_read_value(operation));
        };
        Ok(LocatorBool { value })
    }

    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %locator.page_id.0, operation = operation, run_id = tracing::field::Empty))]
    async fn read_all_strings(
        &self,
        operation: &'static str,
        locator: Locator,
        kind: MultiReadKind,
        context: &CallContext,
    ) -> Result<LocatorStrings, CallError> {
        let (page, _) = self
            .open(&locator.page_id, |_| Ok(None), Some(context))
            .await?;
        tracing::Span::current().record("run_id", page.run.identity.id().as_str());
        let raw = page
            .life
            .call(
                PageEvent::read(context.acts_for_model()),
                reads::read_all(
                    &page.owner,
                    operation,
                    LocatorRef::of(&locator),
                    &page.test_id_attribute,
                    kind,
                ),
            )
            .await?;
        let masks = page.run.keys.secrets().mask().masks();
        let values = raw
            .into_iter()
            .map(|text| masks.apply(&text, Scope::Returned).into_owned())
            .collect();
        Ok(LocatorStrings { values })
    }
}

fn wrong_read_value(operation: &'static str) -> CallError {
    CallError::protocol(
        ProtocolFailure::InternalError,
        format!("`{operation}` returned an unexpected value kind"),
    )
}
