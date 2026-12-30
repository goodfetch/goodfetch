//! Operation handlers for file uploads (`run.upload_file`,
//! `locator.set_input_files`) and file choosers (`file_chooser.set_files`)
//! (ADRs 0056 and 0085; SA-13; pitfall B23).

use goodfetch_engine::{CallContext, CallError, Contribution, Handler};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::actions::SetInputFilesParams;
use goodfetch_protocol::page::files::{
    FILE_CHOOSER_SET_FILES, FileChooserSetFilesParams, RUN_UPLOAD_FILE, RunUploadFileParams,
    UPLOAD_CHUNK, UPLOAD_CHUNK_CREDITS, UploadedFile,
};
use goodfetch_protocol::page::{Acted, TARGET_UNSUPPORTED, TargetUnsupportedDetails};

use super::{Pages, in_call};
use crate::cdp::CdpPage;
use crate::errors::{Call, stopped_by_person};
use crate::guard::{Action, SentMark, check_stop};
use crate::uploads;

/// Unread `$/upload_chunk` notifications allowed per `run.upload_file` call:
/// matches `UPLOAD_CHUNK_CREDITS` (every chunk, including the final `end: true`
/// chunk, consumes one granted credit).
const UPLOAD_INPUT_ROOM: usize = UPLOAD_CHUNK_CREDITS as usize;

/// Registers the `run.upload_file` and `file_chooser.set_files` handlers.
pub(super) fn with_upload_handlers(contribution: Contribution, pages: &Pages) -> Contribution {
    let uploading = pages.clone();
    let choosing = pages.clone();
    contribution
        .with_handler(
            Handler::new(
                &RUN_UPLOAD_FILE,
                move |params: RunUploadFileParams, context: CallContext| {
                    let pages = uploading.clone();
                    in_call((RUN_UPLOAD_FILE.name, context.form()), async move {
                        pages.upload_file(params, &context).await
                    })
                },
            )
            .taking_input(UPLOAD_CHUNK, UPLOAD_INPUT_ROOM),
        )
        .with_handler(Handler::new(
            &FILE_CHOOSER_SET_FILES,
            move |params: FileChooserSetFilesParams, context: CallContext| {
                let pages = choosing.clone();
                in_call((FILE_CHOOSER_SET_FILES.name, context.form()), async move {
                    pages.file_chooser_set_files(params, &context).await
                })
            },
        ))
}

impl Pages {
    /// Streams a file into the Run's directory under credits and answers its
    /// [`UploadId`](goodfetch_protocol::page::files::UploadId).
    async fn upload_file(
        &self,
        params: RunUploadFileParams,
        context: &CallContext,
    ) -> Result<UploadedFile, CallError> {
        let run = self.sessions.live_run(&params.run_id, context).await?;
        let run_uploads = self.sessions.run_uploads(&run).await;
        uploads::stage_streamed(&run.identity, &run.files, &run_uploads, params, context).await
    }

    /// Resolves and stages `params.files` into the Run's directory (refusing
    /// engine-local paths on a Daemon with accounts), then sets them on the
    /// locator's `<input type="file">` through the guard and
    /// `DOM.setFileInputFiles`.
    pub(super) async fn set_input_files(
        &self,
        params: SetInputFilesParams,
        context: &CallContext,
    ) -> Result<Acted, CallError> {
        let (page, _spent) = self
            .open(
                &params.locator.page_id,
                |page| Ok(Some(page.driver.action_deadline().clone())),
                Some(context),
            )
            .await?;
        let shared_host = uploads::is_shared_host(&page.run.identity, context);
        let run_uploads = self.sessions.run_uploads(&page.run).await;
        let staged = uploads::resolve_input_files(
            &page.run.identity,
            &page.run.files,
            &run_uploads,
            &params.files,
            shared_host,
        )
        .await?;
        let acted = self
            .act(
                goodfetch_protocol::page::actions::LOCATOR_SET_INPUT_FILES.name,
                params.locator,
                Ok(Action::SetInputFiles(staged.paths().to_vec())),
                params.force,
                context,
            )
            .await;
        match acted {
            Ok(acted) => {
                staged.commit();
                Ok(acted)
            }
            Err(error) => {
                staged.cleanup(&page.run.identity).await;
                Err(error)
            }
        }
    }

    /// Sets the files on the `<input type="file">` that opened
    /// `params.file_chooser_id` through `DOM.setFileInputFiles`, serialized
    /// as a page Gesture in arrival order (ADR 0085).
    async fn file_chooser_set_files(
        &self,
        params: FileChooserSetFilesParams,
        context: &CallContext,
    ) -> Result<Acted, CallError> {
        let Some(page_id) = params.file_chooser_id.page_id() else {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("unknown file chooser `{}`", params.file_chooser_id.0),
            ));
        };
        let (page, _spent) = self
            .open(
                &page_id,
                |page| Ok(Some(page.driver.action_deadline().clone())),
                Some(context),
            )
            .await?;
        let Some(chooser) = page.owner.file_chooser(&params.file_chooser_id) else {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("unknown file chooser `{}`", params.file_chooser_id.0),
            ));
        };
        if params.files.len() > 1 && !chooser.is_multiple {
            return Err(file_chooser_unsupported(
                format!(
                    "{} accepts an <input type=\"file\" multiple> element for multiple files, but matched a single-file chooser.",
                    FILE_CHOOSER_SET_FILES.name
                ),
                "an <input type=\"file\" multiple> element for multiple files",
                "single-file chooser",
            ));
        }
        let Some(backend_node_id) = chooser.backend_node_id else {
            return Err(file_chooser_unsupported(
                format!(
                    "{} requires a file chooser backed by an <input type=\"file\"> element.",
                    FILE_CHOOSER_SET_FILES.name
                ),
                "an <input type=\"file\"> file chooser",
                "file chooser without DOM node",
            ));
        };
        let shared_host = uploads::is_shared_host(&page.run.identity, context);
        let run_uploads = self.sessions.run_uploads(&page.run).await;
        let staged = uploads::resolve_input_files(
            &page.run.identity,
            &page.run.files,
            &run_uploads,
            &params.files,
            shared_host,
        )
        .await?;
        let set = page
            .life
            .call_gesture(context.acts_for_model(), |stop| {
                set_chooser_files_in_turn(
                    &page,
                    &params.file_chooser_id,
                    backend_node_id,
                    staged.paths(),
                    stop,
                )
            })
            .await;
        if let Some(failure) = page.owner.take_dialog_failure() {
            staged.cleanup(&page.run.identity).await;
            return Err(failure);
        }
        if let Err(error) = set {
            staged.cleanup(&page.run.identity).await;
            return Err(error);
        }
        staged.commit();
        self.sessions
            .persist_page_state(
                &page,
                crate::sessions::PersistContext::after_input(FILE_CHOOSER_SET_FILES.name),
            )
            .await?;
        Ok(Acted {})
    }
}

async fn set_chooser_files_in_turn(
    page: &crate::sessions::OpenPage,
    file_chooser_id: &goodfetch_protocol::page::files::FileChooserId,
    backend_node_id: i64,
    staged_paths: &[String],
    stop: crate::gesture_order::GestureStop,
) -> Result<(), CallError> {
    if let Some(err) = check_stop(&stop) {
        return Err(err);
    }
    let mut turn = if stop.is_active() {
        tokio::select! {
            biased;
            person = stop.stopped() => return Err(stopped_by_person(person)),
            turn = page.owner.turn() => turn?,
        }
    } else {
        page.owner.turn().await?
    };
    let cdp = CdpPage::of(&page.driver);
    let call = Call::Action {
        operation: FILE_CHOOSER_SET_FILES.name,
    };
    if let Some(err) = check_stop(&stop) {
        let _ = cdp.release_held_devices(turn.devices(), &call).await;
        return Err(err);
    }
    let Some(chooser) = page.owner.take_file_chooser(file_chooser_id) else {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("unknown file chooser `{}`", file_chooser_id.0),
        ));
    };
    SentMark {
        window: &page.run.send_window,
        lease: page.lease(),
    }
    .mark(FILE_CHOOSER_SET_FILES.name)
    .await?;
    if let Some(err) = check_stop(&stop) {
        let _ = cdp.release_held_devices(turn.devices(), &call).await;
        return Err(err);
    }
    cdp.set_file_input_files_by_backend_node(
        chooser.session.as_ref(),
        backend_node_id,
        staged_paths,
        &call,
    )
    .await
}

fn file_chooser_unsupported(message: String, accepts: &str, found: &str) -> CallError {
    CallError::new(
        &TARGET_UNSUPPORTED,
        message,
        &TargetUnsupportedDetails {
            action: FILE_CHOOSER_SET_FILES.name.to_owned(),
            accepts: accepts.to_owned(),
            found: found.to_owned(),
        },
    )
}
