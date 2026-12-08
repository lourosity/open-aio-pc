use std::ffi::CStr;

use anyhow::{Context, Result, anyhow};
use windows::Win32::Devices::HumanInterfaceDevice::{
    HidD_GetFeature, HidD_GetInputReport, HidD_SetFeature, HidD_SetOutputReport,
};
use windows::Win32::Foundation::{CloseHandle, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    WriteFile,
};
use windows::core::PCWSTR;

/// Thin RAII wrapper over a Windows HID device handle opened with zero desired access.
///
/// Zero-access handles allow `HidD_SetFeature` and `HidD_GetFeature` on protected
/// mouse/keyboard top-level collections where read/write opens are denied by Windows.
pub struct WinHidDevice {
    handle: HANDLE,
}

// Safety: Win32 file/device `HANDLE`s are kernel-managed handles safe to move across threads.
unsafe impl Send for WinHidDevice {}

impl WinHidDevice {
    pub fn open_zero_access(path: &CStr) -> Result<Self> {
        let path_str = path.to_string_lossy();
        Self::open_zero_access_str(&path_str)
    }

    pub fn open_zero_access_str(path: &str) -> Result<Self> {
        Self::open_with_access(path, 0)
    }

    /// Opens a Windows HID interface with `GENERIC_WRITE` and full read/write sharing,
    /// allowing HID output reports to succeed even while a game holds DirectInput exclusive read access.
    pub fn open_write_shared(path: &CStr) -> Result<Self> {
        let path_str = path.to_string_lossy();
        Self::open_write_shared_str(&path_str)
    }

    pub fn open_write_shared_str(path: &str) -> Result<Self> {
        Self::open_with_access(path, GENERIC_WRITE.0)
    }

    fn open_with_access(path: &str, desired_access: u32) -> Result<Self> {
        let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        // Safety: `wide` is NUL-terminated UTF-16 and lives across the call.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                desired_access,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        }
        .with_context(|| format!("CreateFileW failed for {path}"))?;

        if handle.is_invalid() {
            return Err(anyhow!("invalid handle returned for {path}"));
        }
        Ok(Self { handle })
    }

    pub fn set_feature(&self, report: &[u8]) -> Result<()> {
        if report.is_empty() {
            return Err(anyhow!("feature report buffer cannot be empty"));
        }
        let ok = unsafe {
            HidD_SetFeature(
                self.handle,
                report.as_ptr().cast(),
                u32::try_from(report.len()).context("report length overflow")?,
            )
        };
        if ok == 0 {
            let err = windows::core::Error::from_thread();
            return Err(anyhow!("HidD_SetFeature failed: {err}"));
        }
        Ok(())
    }

    pub fn get_feature(&self, report: &mut [u8]) -> Result<()> {
        if report.is_empty() {
            return Err(anyhow!("feature report buffer cannot be empty"));
        }
        let ok = unsafe {
            HidD_GetFeature(
                self.handle,
                report.as_mut_ptr().cast(),
                u32::try_from(report.len()).context("report length overflow")?,
            )
        };
        if ok == 0 {
            let err = windows::core::Error::from_thread();
            return Err(anyhow!("HidD_GetFeature failed: {err}"));
        }
        Ok(())
    }

    pub fn get_input_report(&self, report: &mut [u8]) -> Result<()> {
        if report.is_empty() {
            return Err(anyhow!("input report buffer cannot be empty"));
        }
        let ok = unsafe {
            HidD_GetInputReport(
                self.handle,
                report.as_mut_ptr().cast(),
                u32::try_from(report.len()).context("report length overflow")?,
            )
        };
        if ok == 0 {
            let err = windows::core::Error::from_thread();
            return Err(anyhow!("HidD_GetInputReport failed: {err}"));
        }
        Ok(())
    }

    pub fn set_output_report(&self, report: &[u8]) -> Result<()> {
        if report.is_empty() {
            return Err(anyhow!("output report buffer cannot be empty"));
        }
        let ok = unsafe {
            HidD_SetOutputReport(
                self.handle,
                report.as_ptr().cast(),
                u32::try_from(report.len()).context("report length overflow")?,
            )
        };
        if ok == 0 {
            let err = windows::core::Error::from_thread();
            return Err(anyhow!("HidD_SetOutputReport failed: {err}"));
        }
        Ok(())
    }

    /// Writes an output report using `WriteFile` first (interrupt OUT endpoint), falling back to `HidD_SetOutputReport`.
    pub fn write_output_report(&self, report: &[u8]) -> Result<()> {
        if report.is_empty() {
            return Err(anyhow!("output report buffer cannot be empty"));
        }
        let mut written: u32 = 0;
        // Safety: `report` is a valid readable slice and `written` is stack-allocated.
        if unsafe { WriteFile(self.handle, Some(report), Some(&mut written), None) }.is_ok()
            && written as usize == report.len()
        {
            return Ok(());
        }
        self.set_output_report(report)
    }
}

impl Drop for WinHidDevice {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            // Safety: `self.handle` is owned by this wrapper and closed exactly once on drop.
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}
