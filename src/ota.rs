//! Keeps a custom firmware flash from becoming a device's permanent update
//! source.
//!
//! Flashing a URL on Tasmota stores it in `OtaUrl`, which every later default
//! update installs from. plugboard records what it wrote and what was there
//! before, so it can put the earlier URL back. It never resets `OtaUrl` to the
//! firmware default (`OtaUrl 1`): that would discard a URL the owner configured,
//! and the default belongs to whichever firmware is running, the custom one
//! included.
//!
//! A Shelly installs from a URL once and does not keep it, so nothing is
//! recorded for one.

use switchkit::{DeviceTarget, SmartDevice, Vendor};

use crate::config::CustomOta;
use crate::error::AppError;
use crate::ops;
use crate::state::AppState;

/// Flash the image at `url`. On Tasmota, first record the URL it displaces.
pub async fn flash_url(
    state: &AppState,
    client: &dyn SmartDevice,
    target: &DeviceTarget,
    host: &str,
    vendor: Vendor,
    url: &str,
) -> Result<(), AppError> {
    if vendor != Vendor::Tasmota {
        ops::firmware_update(client, target, Some(url)).await?;
        return Ok(());
    }
    let current = device_ota_url(client, target).await?;
    let (mut written, previous) = match record(state, host).await {
        Some(r) if r.written.contains(&current) => (r.written, r.previous),
        _ => (Vec::new(), current),
    };
    // Flashing the earlier URL again leaves nothing to put back.
    let custom = url != previous;
    if custom {
        if !written.iter().any(|w| w == url) {
            written.push(url.to_string());
        }
        // Saved before the device is touched: a flash that cannot be undone
        // later is not started.
        store(state, host, Some(CustomOta { written, previous })).await?;
    }
    ops::firmware_update(client, target, Some(url)).await?;
    if !custom {
        forget(state, host).await;
    }
    Ok(())
}

/// Run the device's default update. A device still pointing at an image
/// plugboard flashed gets its earlier URL back first; `unattended` updates
/// leave such a device alone, since replacing a deliberately chosen image needs
/// someone to ask. Returns whether an update was commanded.
pub async fn flash_default(
    state: &AppState,
    client: &dyn SmartDevice,
    target: &DeviceTarget,
    host: &str,
    unattended: bool,
) -> Result<bool, AppError> {
    let Some(record) = record(state, host).await else {
        ops::firmware_update(client, target, None).await?;
        return Ok(true);
    };
    if record
        .written
        .contains(&device_ota_url(client, target).await?)
    {
        if unattended {
            return Ok(false);
        }
        ops::firmware_update(client, target, Some(&record.previous)).await?;
        forget(state, host).await;
    } else {
        // Someone has pointed the device elsewhere since: theirs to keep.
        forget(state, host).await;
        ops::firmware_update(client, target, None).await?;
    }
    Ok(true)
}

async fn device_ota_url(
    client: &dyn SmartDevice,
    target: &DeviceTarget,
) -> Result<String, AppError> {
    ops::config_get(client, target, "OtaUrl")
        .await?
        .get("OtaUrl")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| AppError::Core("the device did not report its OtaUrl".into()))
}

async fn record(state: &AppState, host: &str) -> Option<CustomOta> {
    let config = state.inner.config.read().await;
    let device = config.devices.iter().find(|d| d.host == host)?;
    device.custom_ota.clone()
}

/// Persist `record` for the device, leaving the config as it was when the save
/// fails.
async fn store(state: &AppState, host: &str, record: Option<CustomOta>) -> Result<(), AppError> {
    let replaced = replace(state, host, record).await;
    if let Err(e) = state.save_config().await {
        replace(state, host, replaced).await;
        return Err(AppError::Internal(format!("could not save config: {e}")));
    }
    Ok(())
}

async fn replace(state: &AppState, host: &str, record: Option<CustomOta>) -> Option<CustomOta> {
    let mut config = state.inner.config.write().await;
    let device = config.devices.iter_mut().find(|d| d.host == host)?;
    std::mem::replace(&mut device.custom_ota, record)
}

/// Drop a record that no longer applies. A failed save only leaves it to be
/// found stale, and dropped, on the next update.
async fn forget(state: &AppState, host: &str) {
    if record(state, host).await.is_some()
        && let Err(e) = store(state, host, None).await
    {
        tracing::warn!(error = %e, "could not clear the custom firmware record");
    }
}
