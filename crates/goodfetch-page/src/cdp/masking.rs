//! The primitive that has a page show other values than its machine's
//! through the browser's own overrides (ADR 0035's `basic` Fingerprint
//! method): its user agent and client hints, its screen, its time zone,
//! its locale, its geolocation and its core count; and the one that has it
//! run a script in each document's main world before the document's own,
//! from its opening (`js_injection`).
//!
//! An out-of-process frame takes the same overrides on its own target but
//! for its screen, which Chromium sets on the top-level target alone (ADR
//! 0035, #4001), so the frame's stays its display's. A worker takes those it
//! reads: its user agent, through `Network`, which its requests, client
//! hints and dedicated worker's `navigator.userAgent` read (shared and
//! service workers read `navigator.userAgent` from the browser's launch
//! `--user-agent`, and every worker's `navigator.platform` stays the host's
//! under `basic`, ADR 0035), its time zone and its core count; its locale is
//! its page's, which Chromium refuses to override a second time, and it has
//! no screen and no geolocation.

use goodfetch_cdp::generated::{emulation, page};
use goodfetch_engine::CallError;

use super::CdpPage;
use super::driver::identity::{Emulated, Geolocation, ScreenSize, languages, metadata};

impl CdpPage {
    /// Has the page show `values` in place of its machine's, from now on,
    /// within a deadline of opening a page.
    ///
    /// # Errors
    ///
    /// The code of opening a page when the browser refuses.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave some of the values set.
    pub(crate) async fn emulate_opening(&self, values: &Emulated) -> Result<(), CallError> {
        self.apply_emulated(values, false).await
    }

    /// Re-applies `values` after a Lent page's attach ends (ADR 0089; #921).
    /// Clears any prior locale override first so Chromium never rejects the
    /// replacement with "Another locale override is already in effect".
    ///
    /// # Errors
    ///
    /// The code of opening a page when the browser refuses.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave some of the values set.
    pub(crate) async fn reapply_emulate_opening(&self, values: &Emulated) -> Result<(), CallError> {
        self.apply_emulated(values, true).await
    }

    async fn apply_emulated(
        &self,
        values: &Emulated,
        clear_locale_first: bool,
    ) -> Result<(), CallError> {
        if let Some(agent) = &values.user_agent {
            self.page
                .opening_command(&emulation::SetUserAgentOverrideParams {
                    user_agent: agent.user_agent.clone(),
                    accept_language: agent.accept_language.as_deref().map(languages),
                    platform: Some(agent.platform.clone()),
                    user_agent_metadata: agent.client_hints.as_ref().map(metadata),
                })
                .await?;
        }
        if let Some(screen) = values.screen {
            self.page.opening_command(&screen_size(screen)).await?;
        }
        if let Some(zone) = &values.time_zone {
            self.page
                .opening_command(&emulation::SetTimezoneOverrideParams {
                    timezone_id: zone.clone(),
                })
                .await?;
        }
        if let Some(locale) = &values.locale {
            if clear_locale_first {
                self.page
                    .opening_command(&emulation::SetLocaleOverrideParams { locale: None })
                    .await?;
            }
            self.page
                .opening_command(&emulation::SetLocaleOverrideParams {
                    locale: Some(locale.clone()),
                })
                .await?;
        }
        if let Some(position) = values.geolocation {
            self.page.opening_command(&geolocation(position)).await?;
        }
        if let Some(cores) = values.core_count {
            self.page
                .opening_command(&emulation::SetHardwareConcurrencyOverrideParams {
                    hardware_concurrency: i64::from(cores),
                })
                .await?;
        }
        Ok(())
    }

    /// Has the worker this page drives show those of `values` a worker
    /// reads, its user agent, time zone and core count, from now on,
    /// within a deadline of opening a page.
    ///
    /// # Errors
    ///
    /// The code of opening a page when the browser refuses.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave some of the values set.
    pub(crate) async fn emulate_worker_opening(&self, values: &Emulated) -> Result<(), CallError> {
        self.page.emulate_worker_opening(values).await
    }

    /// Has each service and shared worker of the page's browser context
    /// show those of `values` a worker reads before it runs, as
    /// [`Self::emulate_worker_opening`] has; the first values given for a
    /// context hold until it closes.
    pub(crate) fn emulate_in_context_workers(&self, values: Emulated) {
        self.page.emulate_in_context_workers(values);
    }

    /// Adds `source` to the scripts run in the main world of every document
    /// the page loads from now on, and of the one it holds now, before
    /// their own scripts, within a deadline of opening a page.
    ///
    /// # Errors
    ///
    /// The code of opening a page when the browser refuses.
    pub(crate) async fn add_init_script_opening(&self, source: String) -> Result<(), CallError> {
        self.add_init_script_opening_id(source).await.map(drop)
    }

    /// Adds `source` as an opening init script (running immediately on the
    /// current document) and returns Chromium's script identifier so a later
    /// re-apply can replace it without duplicating scripts (#921).
    ///
    /// # Errors
    ///
    /// The code of opening a page when the browser refuses.
    pub(crate) async fn add_init_script_opening_id(
        &self,
        source: String,
    ) -> Result<String, CallError> {
        self.page
            .opening_command(&page::AddScriptToEvaluateOnNewDocumentParams {
                source,
                world_name: None,
                include_command_line_api: None,
                run_immediately: Some(true),
            })
            .await
            .map(|added| added.identifier)
    }

    /// Removes a previously added opening init script by identifier (#921).
    ///
    /// # Errors
    ///
    /// The code of opening a page when the browser refuses.
    pub(crate) async fn remove_init_script_opening(
        &self,
        identifier: String,
    ) -> Result<(), CallError> {
        self.page
            .opening_command(&page::RemoveScriptToEvaluateOnNewDocumentParams { identifier })
            .await
            .map(drop)
    }
}

/// The override that has a page's screen report `screen`: a width, height
/// and scale factor of 0 leave the viewport and pixel ratio the window's.
fn screen_size(screen: ScreenSize) -> emulation::SetDeviceMetricsOverrideParams {
    emulation::SetDeviceMetricsOverrideParams {
        width: 0,
        height: 0,
        device_scale_factor: 0.0,
        mobile: false,
        scale: None,
        screen_width: Some(i64::from(screen.width)),
        screen_height: Some(i64::from(screen.height)),
        position_x: None,
        position_y: None,
        dont_set_visible_size: None,
        screen_orientation: None,
        viewport: None,
        display_feature: None,
        device_posture: None,
        scrollbar_type: None,
        screen_orientation_lock_emulation: None,
        viewport_meta: None,
        text_layout_mode: None,
    }
}

/// The override that has a page's geolocation answer `position`.
const fn geolocation(position: Geolocation) -> emulation::SetGeolocationOverrideParams {
    emulation::SetGeolocationOverrideParams {
        latitude: Some(position.latitude),
        longitude: Some(position.longitude),
        accuracy: Some(position.accuracy),
        altitude: None,
        altitude_accuracy: None,
        heading: None,
        speed: None,
    }
}

#[cfg(test)]
mod tests;
