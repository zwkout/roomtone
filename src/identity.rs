//! Windows に「Roomtone というアプリ」として見せるための下ごしらえと、ログオン時の自動起動.
//!
//! メディアパネルのアプリ名とアイコンは 2 系統から取られる:
//!   1. Windows 標準のフライアウト … プロセスが名乗る AUMID を、スタートメニューの .lnk から逆引き
//!   2. FluentFlyout などサードパーティ … 再生しているプロセスの exe に埋まったアイコン
//!
//! 2 は build.rs で exe に埋めてあるので、ここでは 1 の .lnk だけ用意する。
//! 旧名 (SonosMod) の設定・ショートカット・自動起動は [`migrate_from_old_name`] で引っ越す。

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemAlloc, IPersistFile, STGM_READ};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegDeleteValueW, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::{IShellLinkW, SetCurrentProcessExplicitAppUserModelID, ShellLink};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::core::{Interface, PWSTR, Result};

use crate::util::WideString;
use crate::{error, info, warn};

pub const AUMID: &str = "Roomtone.NowPlaying";

/// ファイル名がそのままメディアパネルの表示名になる.
const LINK_NAME: &str = "Roomtone.lnk";

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "Roomtone";

fn exe_path() -> PathBuf {
    std::env::current_exe().unwrap_or_default()
}

fn programs_dir() -> PathBuf {
    crate::util::env_dir("APPDATA").join(r"Microsoft\Windows\Start Menu\Programs")
}

fn link_path() -> PathBuf {
    programs_dir().join(LINK_NAME)
}

/// 旧名 (SonosMod) の設定・キャッシュ・ショートカット・自動起動を引き継ぐ. 新しい側に何も無いときだけ動く.
pub fn migrate_from_old_name() {
    use crate::util::{OLD_NAME, env_dir, local_dir, roaming_dir};

    // 設定とジャケットのキャッシュ (新しい側が無いときだけ写す)
    for (old, new) in [
        (env_dir("APPDATA").join(OLD_NAME).join("settings.json"), roaming_dir().join("settings.json")),
        (env_dir("LOCALAPPDATA").join(OLD_NAME).join("artwork-cache.json"), local_dir().join("artwork-cache.json")),
    ] {
        if old.exists() && !new.exists() {
            let copied = new.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::copy(&old, &new));
            match copied {
                Ok(_) => info!("旧名の設定を引き継ぎました: {} → {}", old.display(), new.display()),
                Err(e) => warn!("旧名の設定を引き継げませんでした ({}): {e}", old.display()),
            }
        }
    }

    // スタートメニューの旧ショートカット (旧名の exe を指しているものだけ消す. 本家 Sonos のものには触らない)
    let old_link = programs_dir().join("Sonos.lnk");
    if let Ok(Some(target)) = read_shortcut_target(&old_link)
        && Path::new(&target).file_name().is_some_and(|n| n.eq_ignore_ascii_case(format!("{OLD_NAME}.exe").as_str()))
    {
        match std::fs::remove_file(&old_link) {
            Ok(()) => info!("旧名のショートカットを削除: {}", old_link.display()),
            Err(e) => warn!("旧名のショートカットを削除できませんでした: {e}"),
        }
    }

    // ログオン時の自動起動 (旧名で登録してあれば、新しい名前で登録し直す)
    if let Some(key) = open_run_key(KEY_READ | KEY_SET_VALUE) {
        let old = WideString::new(OLD_NAME);
        let had_old = unsafe { RegQueryValueExW(key, old.pcwstr(), None, None, None, None) } == ERROR_SUCCESS;
        if had_old {
            unsafe {
                let _ = RegDeleteValueW(key, old.pcwstr());
            }
        }
        unsafe {
            let _ = RegCloseKey(key);
        }
        if had_old {
            match set_startup_enabled(true) {
                Ok(()) => info!("ログオン時の起動を新しい名前で登録し直しました"),
                Err(e) => warn!("ログオン時の起動を登録し直せませんでした: {e:?}"),
            }
        }
    }
}

/// SMTC を作る前に呼ぶ.
pub fn apply_to_process() {
    if let Err(e) = unsafe { SetCurrentProcessExplicitAppUserModelID(WideString::new(AUMID).pcwstr()) } {
        warn!("AUMID を設定できませんでした: {e}");
    }
}

/// スタートメニューの Roomtone.lnk がこの exe を指していなければ作り直す. COM を初期化したスレッドで呼ぶ.
pub fn ensure_shortcut() {
    let link = link_path();
    let exe = exe_path();
    let current = read_shortcut_target(&link).ok().flatten();
    if current.is_some_and(|t| t.eq_ignore_ascii_case(&exe.to_string_lossy())) {
        return;
    }
    match write_shortcut(&link, &exe) {
        Ok(()) => info!("ショートカットを作成: {} → {}", link.display(), exe.display()),
        Err(e) => error!("スタートメニューのショートカットを作れませんでした (表示名が「不明なアプリ」になります): {e}"),
    }
}

fn read_shortcut_target(path: &Path) -> Result<Option<String>> {
    if !path.exists() {
        return Ok(None);
    }
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.cast::<IPersistFile>()?.Load(WideString::new(&path.to_string_lossy()).pcwstr(), STGM_READ)?;
        let mut buf = [0u16; 1024];
        link.GetPath(&mut buf, std::ptr::null_mut(), 0)?;
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Ok(Some(String::from_utf16_lossy(&buf[..len])))
    }
}

fn write_shortcut(path: &Path, target: &Path) -> Result<()> {
    let target_w = WideString::new(&target.to_string_lossy());
    let dir_w = WideString::new(&target.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default());
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(target_w.pcwstr())?;
        link.SetWorkingDirectory(dir_w.pcwstr())?;
        link.SetIconLocation(target_w.pcwstr(), 0)?;
        link.SetDescription(WideString::new("Sonos で流れている曲を Windows と Discord に表示").pcwstr())?;

        // AppUserModel.ID は VT_LPWSTR で入れる. PROPVARIANT は drop で PropVariantClear (= CoTaskMemFree) を
        // 呼ぶので、文字列は CoTaskMemAlloc で用意する (Rust の Vec を渡すとヒープが壊れる)
        let aumid: Vec<u16> = AUMID.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = aumid.len() * 2;
        let buf = CoTaskMemAlloc(bytes) as *mut u16;
        if buf.is_null() {
            return Err(windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY));
        }
        std::ptr::copy_nonoverlapping(aumid.as_ptr(), buf, aumid.len());
        let mut value = PROPVARIANT::default();
        let inner = &mut *value.Anonymous.Anonymous;
        inner.vt = VT_LPWSTR;
        inner.Anonymous.pwszVal = PWSTR(buf);
        let store: IPropertyStore = link.cast()?;
        store.SetValue(&PKEY_AppUserModel_ID, &value)?;
        store.Commit()?;

        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        link.cast::<IPersistFile>()?.Save(WideString::new(&path.to_string_lossy()).pcwstr(), true)?;
    }
    Ok(())
}

// -- ログオン時の自動起動 (HKCU\...\Run) ------------------------------------

fn open_run_key(access: windows::Win32::System::Registry::REG_SAM_FLAGS) -> Option<HKEY> {
    let mut key = HKEY::default();
    let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, WideString::new(RUN_KEY).pcwstr(), None, access, &mut key) };
    (rc == ERROR_SUCCESS).then_some(key)
}

pub fn startup_enabled() -> bool {
    let Some(key) = open_run_key(KEY_READ) else { return false };
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let rc = unsafe {
        RegQueryValueExW(
            key,
            WideString::new(RUN_VALUE).pcwstr(),
            None,
            None,
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut size),
        )
    };
    unsafe {
        let _ = RegCloseKey(key);
    }
    if rc != ERROR_SUCCESS {
        return false;
    }
    let len = (size as usize / 2).min(buf.len());
    let value = String::from_utf16_lossy(&buf[..len]);
    value.trim_end_matches('\0').trim_matches('"').eq_ignore_ascii_case(&exe_path().to_string_lossy())
}

pub fn set_startup_enabled(on: bool) -> std::result::Result<(), WIN32_ERROR> {
    let Some(key) = open_run_key(KEY_SET_VALUE) else {
        return Err(windows::Win32::Foundation::ERROR_ACCESS_DENIED);
    };
    let name = WideString::new(RUN_VALUE);
    let rc = unsafe {
        if on {
            let value: Vec<u16> =
                format!("\"{}\"", exe_path().display()).encode_utf16().chain(std::iter::once(0)).collect();
            let bytes = std::slice::from_raw_parts(value.as_ptr() as *const u8, value.len() * 2);
            RegSetValueExW(key, name.pcwstr(), None, REG_SZ, Some(bytes))
        } else {
            match RegDeleteValueW(key, name.pcwstr()) {
                rc if rc == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND => ERROR_SUCCESS,
                rc => rc,
            }
        }
    };
    unsafe {
        let _ = RegCloseKey(key);
    }
    if rc == ERROR_SUCCESS { Ok(()) } else { Err(rc) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};

    /// PROPVARIANT の解放を間違えるとここでヒープが壊れて落ちる.
    #[test]
    fn shortcut_roundtrip() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let dir = std::env::temp_dir().join(format!("roomtone-test-{}", std::process::id()));
        let link = dir.join("test.lnk");
        let target = std::env::current_exe().unwrap();
        for _ in 0..3 {
            write_shortcut(&link, &target).unwrap();
        }
        let read = read_shortcut_target(&link).unwrap().unwrap();
        assert!(read.eq_ignore_ascii_case(&target.to_string_lossy()));
        let _ = std::fs::remove_dir_all(dir);
    }
}
