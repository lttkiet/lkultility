use crate::debug_log::log_line;
use crate::icc::{write_icc_profile, GammaLut};
use ddc_hi::{Ddc, Display};
use display_info::DisplayInfo;
use std::path::PathBuf;

/// Standard DDC/CI VCP feature codes for color/luminance matching.
pub const VCP_BRIGHTNESS: u8 = 0x10;
pub const VCP_CONTRAST: u8 = 0x12;
pub const VCP_RED_GAIN: u8 = 0x16;
pub const VCP_GREEN_GAIN: u8 = 0x18;
pub const VCP_BLUE_GAIN: u8 = 0x1A;

#[derive(Clone, Debug)]
pub struct MonitorDescriptor {
    pub index: usize,
    pub name: String,
    pub friendly_name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub is_primary: bool,
    pub ddc_supported: bool,
    pub brightness: Option<u16>,
    pub contrast: Option<u16>,
    pub red_gain: Option<u16>,
    pub green_gain: Option<u16>,
    pub blue_gain: Option<u16>,
    pub init_brightness: Option<u16>,
    pub init_contrast: Option<u16>,
    pub init_red_gain: Option<u16>,
    pub init_green_gain: Option<u16>,
    pub init_blue_gain: Option<u16>,
    pub max_brightness: u16,
    pub max_contrast: u16,
    pub max_gain: u16,
}

pub struct MonitorManager {
    pub monitors: Vec<MonitorDescriptor>,
    ddc_displays: Vec<Option<usize>>, // index into freshly enumerated ddc_hi::Display list
}

impl MonitorManager {
    pub fn discover() -> Self {
        let infos = DisplayInfo::all().unwrap_or_default();
        let mut ddc_list = Display::enumerate();

        let mut monitors = Vec::new();
        let mut ddc_displays = Vec::new();

        for (idx, info) in infos.iter().enumerate() {
            let friendly = if info.friendly_name.is_empty() {
                info.name.clone()
            } else {
                info.friendly_name.clone()
            };

            // Match display_info entry to a DDC display by model/name (never blindly by index,
            // because internal laptop panels often don't expose DDC/CI).
            let friendly_lower = friendly.to_lowercase();
            let name_lower = info.name.to_lowercase();
            let matched_ddc_idx = ddc_list
                .iter()
                .position(|d| {
                    if let Some(model) = &d.info.model_name {
                        let m = model.to_lowercase();
                        !m.is_empty() && (friendly_lower.contains(&m) || m.contains(&friendly_lower))
                    } else {
                        false
                    }
                })
                .or_else(|| {
                    ddc_list.iter().position(|d| {
                        let id_l = d.info.id.to_lowercase();
                        !name_lower.is_empty() && id_l.contains(&name_lower)
                    })
                })
                .or_else(|| {
                    // Only fall back to index matching if counts match exactly
                    if ddc_list.len() == infos.len() {
                        Some(idx)
                    } else {
                        None
                    }
                });

            let mut ddc_supported = false;
            let mut brightness = None;
            let mut contrast = None;
            let mut red_gain = None;
            let mut green_gain = None;
            let mut blue_gain = None;
            let mut max_brightness = 100u16;
            let mut max_contrast = 100u16;
            let mut max_gain = 100u16;

            if let Some(d_idx) = matched_ddc_idx {
                let d = &mut ddc_list[d_idx];
                if let Ok(v) = d.handle.get_vcp_feature(VCP_BRIGHTNESS) {
                    ddc_supported = true;
                    brightness = Some(v.value());
                    max_brightness = v.maximum().max(1);
                }
                if let Ok(v) = d.handle.get_vcp_feature(VCP_CONTRAST) {
                    contrast = Some(v.value());
                    max_contrast = v.maximum().max(1);
                }
                if let Ok(v) = d.handle.get_vcp_feature(VCP_RED_GAIN) {
                    red_gain = Some(v.value());
                    max_gain = v.maximum().max(1);
                }
                if let Ok(v) = d.handle.get_vcp_feature(VCP_GREEN_GAIN) {
                    green_gain = Some(v.value());
                }
                if let Ok(v) = d.handle.get_vcp_feature(VCP_BLUE_GAIN) {
                    blue_gain = Some(v.value());
                }
            }

            log_line(&format!(
                "Discover Mon #{}: name='{}' friendly='{}' {}x{} ddc={} bri={:?} con={:?} rgb_gain=({:?},{:?},{:?})",
                idx, info.name, friendly, info.width, info.height, ddc_supported,
                brightness, contrast, red_gain, green_gain, blue_gain
            ));

            monitors.push(MonitorDescriptor {
                index: idx,
                name: info.name.clone(),
                friendly_name: friendly,
                x: info.x,
                y: info.y,
                width: info.width,
                height: info.height,
                is_primary: info.is_primary,
                ddc_supported,
                brightness,
                contrast,
                red_gain,
                green_gain,
                blue_gain,
                init_brightness: brightness,
                init_contrast: contrast,
                init_red_gain: red_gain,
                init_green_gain: green_gain,
                init_blue_gain: blue_gain,
                max_brightness,
                max_contrast,
                max_gain,
            });
            ddc_displays.push(matched_ddc_idx);
        }

        Self {
            monitors,
            ddc_displays,
        }
    }

    /// Set a DDC/CI VCP feature on monitor `mon_idx` and update cached state.
    pub fn set_vcp(&mut self, mon_idx: usize, code: u8, value: u16) -> anyhow::Result<()> {
        let Some(Some(ddc_idx)) = self.ddc_displays.get(mon_idx).copied() else {
            anyhow::bail!("DDC/CI not available for monitor {}", mon_idx);
        };
        let mut ddc_list = Display::enumerate();
        let d = ddc_list
            .get_mut(ddc_idx)
            .ok_or_else(|| anyhow::anyhow!("DDC display index {} out of range", ddc_idx))?;

        d.handle.set_vcp_feature(code, value)?;
        log_line(&format!("DDC set Mon #{} VCP 0x{:02X} = {}", mon_idx, code, value));

        if let Some(m) = self.monitors.get_mut(mon_idx) {
            match code {
                VCP_BRIGHTNESS => m.brightness = Some(value),
                VCP_CONTRAST => m.contrast = Some(value),
                VCP_RED_GAIN => m.red_gain = Some(value),
                VCP_GREEN_GAIN => m.green_gain = Some(value),
                VCP_BLUE_GAIN => m.blue_gain = Some(value),
                _ => {}
            }
        }
        Ok(())
    }

    /// Apply a live 1D gamma LUT to monitor `mon_idx` for immediate visual feedback.
    pub fn apply_live_lut(&self, mon_idx: usize, lut: &GammaLut) -> anyhow::Result<()> {
        let mon = self
            .monitors
            .get(mon_idx)
            .ok_or_else(|| anyhow::anyhow!("Invalid monitor index {}", mon_idx))?;
        let res = platform::apply_live_lut(&mon.name, lut);
        log_line(&format!(
            "apply_live_lut Mon #{} ('{}') mid=({},{},{}) top=({},{},{}) -> {:?}",
            mon_idx,
            mon.name,
            lut.r[128],
            lut.g[128],
            lut.b[128],
            lut.r[255],
            lut.g[255],
            lut.b[255],
            res
        ));
        res
    }

    /// Generate an ICC profile file and register/activate it on the OS.
    pub fn save_and_apply_icc(
        &self,
        mon_idx: usize,
        lut: &GammaLut,
    ) -> anyhow::Result<PathBuf> {
        let mon = self
            .monitors
            .get(mon_idx)
            .ok_or_else(|| anyhow::anyhow!("Invalid monitor index {}", mon_idx))?;

        let dir = profile_output_dir();
        let safe_name: String = mon
            .friendly_name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let icc_path = dir.join(format!("color_matcher_mon{}_{}.icc", mon_idx, safe_name));
        let desc = format!("Color Matcher - {} (#{})", mon.friendly_name, mon_idx);

        write_icc_profile(&icc_path, &desc, lut)?;
        let res = platform::install_and_activate_icc(&mon.name, &icc_path);
        log_line(&format!(
            "save_and_activate_icc Mon #{} -> {:?} ({:?})",
            mon_idx, icc_path, res
        ));
        res?;
        Ok(icc_path)
    }

    /// Reset live LUTs on all monitors back to identity.
    pub fn reset_all_luts(&self) {
        let identity = GammaLut::identity();
        for mon in &self.monitors {
            let _ = platform::apply_live_lut(&mon.name, &identity);
        }
    }

    /// Restore DDC/CI brightness, contrast & RGB gains to the values captured at startup.
    pub fn restore_initial_ddc(&mut self) {
        let snapshots: Vec<(usize, Option<u16>, Option<u16>, Option<u16>, Option<u16>, Option<u16>)> = self
            .monitors
            .iter()
            .filter(|m| m.ddc_supported)
            .map(|m| {
                (
                    m.index,
                    m.init_brightness,
                    m.init_contrast,
                    m.init_red_gain,
                    m.init_green_gain,
                    m.init_blue_gain,
                )
            })
            .collect();

        for (idx, bri, con, r, g, b) in snapshots {
            if let Some(v) = bri {
                let _ = self.set_vcp(idx, VCP_BRIGHTNESS, v);
            }
            if let Some(v) = con {
                let _ = self.set_vcp(idx, VCP_CONTRAST, v);
            }
            if let Some(v) = r {
                let _ = self.set_vcp(idx, VCP_RED_GAIN, v);
            }
            if let Some(v) = g {
                let _ = self.set_vcp(idx, VCP_GREEN_GAIN, v);
            }
            if let Some(v) = b {
                let _ = self.set_vcp(idx, VCP_BLUE_GAIN, v);
            }
        }
    }
}

fn profile_output_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(appdata).join("color-matcher").join("profiles");
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("icc");
        }
    }
    PathBuf::from("profiles")
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Graphics::Gdi::{
        CreateDCW, DeleteDC, EnumDisplayDevicesW, DISPLAY_DEVICEW,
    };
    use windows_sys::Win32::UI::ColorSystem::{
        InstallColorProfileW, SetDeviceGammaRamp, WcsAssociateColorProfileWithDevice,
        WcsSetDefaultColorProfile, WcsSetUsePerUserProfiles, CPST_NONE, CPT_ICC,
        WCS_PROFILE_MANAGEMENT_SCOPE_CURRENT_USER,
    };

    const EDD_GET_DEVICE_INTERFACE_NAME: u32 = 1;
    const CLASS_MONITOR: u32 = 0x6D6E7472; // 'mntr'

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    pub fn apply_live_lut(display_name: &str, lut: &GammaLut) -> anyhow::Result<()> {
        let wide_name = to_wide(display_name);
        let wide_driver = to_wide("DISPLAY");

        let mut ramp = [0u16; 256 * 3];
        ramp[0..256].copy_from_slice(&lut.r);
        ramp[256..512].copy_from_slice(&lut.g);
        ramp[512..768].copy_from_slice(&lut.b);

        unsafe {
            let hdc = CreateDCW(
                wide_driver.as_ptr(),
                wide_name.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
            );
            if hdc.is_null() {
                anyhow::bail!("CreateDCW failed for {}", display_name);
            }
            let ok = SetDeviceGammaRamp(hdc, ramp.as_ptr() as *const _);
            DeleteDC(hdc);
            if ok == 0 {
                anyhow::bail!("SetDeviceGammaRamp failed for {}", display_name);
            }
        }
        Ok(())
    }

    pub fn install_and_activate_icc(
        display_name: &str,
        icc_path: &std::path::Path,
    ) -> anyhow::Result<()> {
        let path_str = icc_path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("Invalid ICC path"))?;
        let wide_path = to_wide(path_str);
        let file_name = icc_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow::anyhow!("Invalid ICC filename"))?;
        let wide_filename = to_wide(file_name);

        let monitor_device_id = get_monitor_device_id(display_name)
            .unwrap_or_else(|| display_name.to_string());
        let wide_dev = to_wide(&monitor_device_id);

        unsafe {
            // Install profile into Windows spool\drivers\color (may require admin if not already there;
            // if InstallColorProfileW fails without admin, we still try WCS per-user association)
            let _ = InstallColorProfileW(std::ptr::null(), wide_path.as_ptr());

            let _ = WcsSetUsePerUserProfiles(wide_dev.as_ptr(), CLASS_MONITOR, 1);

            let assoc_ok = WcsAssociateColorProfileWithDevice(
                WCS_PROFILE_MANAGEMENT_SCOPE_CURRENT_USER,
                wide_filename.as_ptr(),
                wide_dev.as_ptr(),
            );
            if assoc_ok == 0 {
                tracing::warn!(
                    "WcsAssociateColorProfileWithDevice returned 0 for {}",
                    monitor_device_id
                );
            }

            let def_ok = WcsSetDefaultColorProfile(
                WCS_PROFILE_MANAGEMENT_SCOPE_CURRENT_USER,
                wide_dev.as_ptr(),
                CPT_ICC,
                CPST_NONE,
                0,
                wide_filename.as_ptr(),
            );
            if def_ok == 0 {
                tracing::warn!(
                    "WcsSetDefaultColorProfile returned 0 for {}",
                    monitor_device_id
                );
            }
        }
        Ok(())
    }

    fn get_monitor_device_id(display_name: &str) -> Option<String> {
        let wide_disp = to_wide(display_name);
        unsafe {
            let mut dd: DISPLAY_DEVICEW = std::mem::zeroed();
            dd.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
            if EnumDisplayDevicesW(
                wide_disp.as_ptr(),
                0,
                &mut dd,
                EDD_GET_DEVICE_INTERFACE_NAME,
            ) != 0
            {
                let end = dd
                    .DeviceID
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(dd.DeviceID.len());
                let s = String::from_utf16_lossy(&dd.DeviceID[..end]);
                if !s.is_empty() {
                    return Some(s);
                }
            }
        }
        None
    }
}

#[cfg(not(windows))]
mod platform {
    use super::*;
    use std::process::Command;

    pub fn apply_live_lut(display_name: &str, lut: &GammaLut) -> anyhow::Result<()> {
        // On X11, xrandr --gamma can do a coarse RGB gain preview if available.
        // Mid-point (index 128) approximation for quick live feedback before ICC is baked.
        let r_mid = (lut.r[128] as f32 / 32768.0).clamp(0.4, 2.0);
        let g_mid = (lut.g[128] as f32 / 32768.0).clamp(0.4, 2.0);
        let b_mid = (lut.b[128] as f32 / 32768.0).clamp(0.4, 2.0);

        let gamma_arg = format!("{:.3}:{:.3}:{:.3}", r_mid, g_mid, b_mid);
        let _ = Command::new("xrandr")
            .args(["--output", display_name, "--gamma", &gamma_arg])
            .status();
        Ok(())
    }

    pub fn install_and_activate_icc(
        display_name: &str,
        icc_path: &std::path::Path,
    ) -> anyhow::Result<()> {
        let path_str = icc_path.to_string_lossy().to_string();

        // 1. Try KDE Plasma 6 Wayland (kscreen-doctor)
        if std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .to_uppercase()
            .contains("KDE")
        {
            let arg = format!("output.{}.iccProfile", display_name);
            if let Ok(status) = Command::new("kscreen-doctor")
                .args([&arg, &path_str])
                .status()
            {
                if status.success() {
                    return Ok(());
                }
            }
        }

        // 2. Standard colord (GNOME on Ubuntu/openSUSE & X11)
        let _ = Command::new("colormgr")
            .args(["import-profile", &path_str])
            .output();

        // Find matching colord device ID for display_name
        if let Ok(out) = Command::new("colormgr").args(["get-devices"]).output() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let mut current_dev: Option<String> = None;
            let mut matched_dev: Option<String> = None;

            for line in stdout.lines() {
                let trimmed = line.trim();
                if let Some(id) = trimmed.strip_prefix("Device ID:") {
                    current_dev = Some(id.trim().to_string());
                } else if trimmed.contains(display_name) {
                    matched_dev = current_dev.clone();
                    break;
                }
            }

            if let Some(dev_id) = matched_dev {
                if let Some(prof_id) = find_colord_profile_id(&path_str) {
                    let _ = Command::new("colormgr")
                        .args(["device-add-profile", &dev_id, &prof_id])
                        .status();
                    let _ = Command::new("colormgr")
                        .args(["device-make-profile-default", &dev_id, &prof_id])
                        .status();
                    return Ok(());
                }
            }
        }

        // 3. Fallback: dispwin (ArgyllCMS) on X11
        let _ = Command::new("dispwin").args([&path_str]).status();
        Ok(())
    }

    fn find_colord_profile_id(icc_path: &str) -> Option<String> {
        let out = Command::new("colormgr").args(["get-profiles"]).output().ok()?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut current_prof: Option<String> = None;

        for line in stdout.lines() {
            let trimmed = line.trim();
            if let Some(id) = trimmed.strip_prefix("Profile ID:") {
                current_prof = Some(id.trim().to_string());
            } else if trimmed.starts_with("Filename:") && trimmed.contains(icc_path) {
                return current_prof;
            }
        }
        None
    }
}
