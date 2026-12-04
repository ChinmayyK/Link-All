//! "Send via Link All" on Explorer's right-click menu for the Store (MSIX)
//! build. The unpackaged build writes a registry verb instead; a packaged
//! app's registry writes are virtualized, so Explorer never sees them.
//!
//! Explorer creates `SendCommand` through `DllGetClassObject`, in a COM
//! surrogate that has the app's package identity. `Invoke` hands the selected
//! paths to the running (or freshly started) app by activating it with the
//! paths as its command line, which `App.ProcessActivationArgs` pushes.
#![cfg(windows)]

use std::ffi::c_void;

use windows::core::{
    implement, w, Error, Result, BOOL, GUID, HRESULT, IUnknown, Interface, Ref, PCWSTR, PWSTR,
};
use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_FAIL, E_NOTIMPL, E_POINTER, HMODULE, S_FALSE,
    ERROR_INSUFFICIENT_BUFFER,
};
use windows::Win32::Storage::Packaging::Appx::GetCurrentPackageFamilyName;
use windows::Win32::System::Com::{
    CoCreateInstance, IBindCtx, IClassFactory, IClassFactory_Impl, CLSCTX_LOCAL_SERVER,
};
use windows::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
    GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
};
use windows::Win32::UI::Shell::{
    ApplicationActivationManager, IApplicationActivationManager, IEnumExplorerCommand, IExplorerCommand,
    IExplorerCommand_Impl, IShellItemArray, SHStrDupW, AO_NONE, ECF_DEFAULT, ECS_ENABLED, SIGDN_FILESYSPATH,
};

/// Must match the Class Id in Package.appxmanifest.
const CLSID_SEND_COMMAND: GUID = GUID::from_u128(0x7d1c2f64_3b0e_4a58_9c36_e5a4b8f10d27);

/// Link All.exe sits one folder above shell\LinkAll.Shell.dll in the package.
fn app_icon() -> Option<String> {
    let mut module = HMODULE::default();
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(app_icon as *const () as *const u16),
            &mut module,
        )
        .ok()?;
        let mut buf = [0u16; 1024];
        let len = GetModuleFileNameW(Some(module), &mut buf) as usize;
        if len == 0 || len >= buf.len() {
            return None;
        }
        let dll = String::from_utf16_lossy(&buf[..len]);
        let dir = std::path::Path::new(&dll).parent()?.parent()?;
        Some(format!("{},0", dir.join("LinkAll.exe").display()))
    }
}

/// "<package family name>!App": the app's AUMID, from this process's identity.
fn app_user_model_id() -> Result<String> {
    unsafe {
        let mut len = 0u32;
        let rc = GetCurrentPackageFamilyName(&mut len, None);
        if rc != ERROR_INSUFFICIENT_BUFFER {
            return Err(Error::from(HRESULT::from_win32(rc.0)));
        }
        let mut buf = vec![0u16; len as usize];
        let rc = GetCurrentPackageFamilyName(&mut len, Some(PWSTR(buf.as_mut_ptr())));
        if rc.0 != 0 {
            return Err(Error::from(HRESULT::from_win32(rc.0)));
        }
        let name = String::from_utf16_lossy(&buf[..(len as usize).saturating_sub(1)]);
        Ok(format!("{name}!App"))
    }
}

fn selected_paths(items: Option<&IShellItemArray>) -> Result<Vec<String>> {
    let items = items.ok_or_else(|| Error::from(E_POINTER))?;
    let mut paths = Vec::new();
    unsafe {
        for i in 0..items.GetCount()? {
            let name = items.GetItemAt(i)?.GetDisplayName(SIGDN_FILESYSPATH)?;
            paths.push(name.to_string()?);
            windows::Win32::System::Com::CoTaskMemFree(Some(name.0 as *const c_void));
        }
    }
    Ok(paths)
}

#[implement(IExplorerCommand)]
struct SendCommand;

impl IExplorerCommand_Impl for SendCommand_Impl {
    fn GetTitle(&self, _items: Ref<'_, IShellItemArray>) -> Result<PWSTR> {
        unsafe { SHStrDupW(w!("Send via Link All")) }
    }

    fn GetIcon(&self, _items: Ref<'_, IShellItemArray>) -> Result<PWSTR> {
        let icon = app_icon().ok_or_else(|| Error::from(E_FAIL))?;
        let wide: Vec<u16> = icon.encode_utf16().chain(Some(0)).collect();
        unsafe { SHStrDupW(PCWSTR(wide.as_ptr())) }
    }

    fn GetToolTip(&self, _items: Ref<'_, IShellItemArray>) -> Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }

    fn GetCanonicalName(&self) -> Result<GUID> {
        Ok(CLSID_SEND_COMMAND)
    }

    fn GetState(&self, _items: Ref<'_, IShellItemArray>, _slow: BOOL) -> Result<u32> {
        Ok(ECS_ENABLED.0 as u32)
    }

    fn Invoke(&self, items: Ref<'_, IShellItemArray>, _ctx: Ref<'_, IBindCtx>) -> Result<()> {
        let paths = selected_paths(items.as_ref())?;
        if paths.is_empty() {
            return Ok(());
        }
        // Each path quoted; Windows paths cannot contain a double quote.
        let args = paths
            .iter()
            .map(|p| format!("\"{p}\""))
            .collect::<Vec<_>>()
            .join(" ");
        let aumid: Vec<u16> = app_user_model_id()?.encode_utf16().chain(Some(0)).collect();
        let args: Vec<u16> = args.encode_utf16().chain(Some(0)).collect();
        unsafe {
            let manager: IApplicationActivationManager =
                CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_LOCAL_SERVER)?;
            manager.ActivateApplication(PCWSTR(aumid.as_ptr()), PCWSTR(args.as_ptr()), AO_NONE)?;
        }
        Ok(())
    }

    fn GetFlags(&self) -> Result<u32> {
        Ok(ECF_DEFAULT.0 as u32)
    }

    fn EnumSubCommands(&self) -> Result<IEnumExplorerCommand> {
        Err(E_NOTIMPL.into())
    }
}

#[implement(IClassFactory)]
struct Factory;

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<'_, IUnknown>,
        iid: *const GUID,
        object: *mut *mut c_void,
    ) -> Result<()> {
        if !outer.is_null() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let command: IExplorerCommand = SendCommand.into();
        unsafe { command.query(iid, object).ok() }
    }

    fn LockServer(&self, _lock: BOOL) -> Result<()> {
        Ok(())
    }
}

#[no_mangle]
extern "system" fn DllGetClassObject(
    clsid: *const GUID,
    iid: *const GUID,
    object: *mut *mut c_void,
) -> HRESULT {
    if clsid.is_null() || iid.is_null() || object.is_null() {
        return E_POINTER;
    }
    unsafe {
        if *clsid != CLSID_SEND_COMMAND {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let factory: IClassFactory = Factory.into();
        factory.query(iid, object)
    }
}

/// The surrogate keeps the DLL loaded while Explorer holds the command.
#[no_mangle]
extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}
