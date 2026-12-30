//! Native OS system tray integration (Windows Win32 `Shell_NotifyIconW` with custom crisp ARGB icon,
//! graceful no-op fallback on headless Linux).

use crate::manager::DeviceManager;
use crate::updater::AutoUpdater;
use openkkm_core::api::{CommandRequest, CommandResponse, ExecuteStatus};
use std::sync::Arc;
use tokio::sync::watch;

/// X-отчёт из меню трея — через тот же барьер, что и `/Execute`: во время установки
/// обновления или остановки сервера команда не начинается.
pub async fn tray_x_report(manager: &Arc<DeviceManager>, updater: &AutoUpdater) -> CommandResponse {
    let req = CommandRequest {
        command: "XReport".to_string(),
        id_command: Some(format!("tray-x-{}", uuid::Uuid::new_v4())),
        ..CommandRequest::default()
    };
    let Some(_permit) = updater.gate().enter() else {
        let mut resp = CommandResponse::error(
            req.command.clone(),
            req.id_command.clone().unwrap_or_default(),
            req.num_device,
            ExecuteStatus::Error,
            updater.gate().refusal_message(),
        );
        resp.error_kind = Some(openkkm_core::api::ERROR_KIND_BUSY.into());
        return resp;
    };
    manager.execute_command(req).await
}

/// Поиск устройств из меню трея; `false` — барьер закрыт, поиск не запускался.
pub async fn tray_discover(manager: &DeviceManager, updater: &AutoUpdater) -> bool {
    let Some(_permit) = updater.gate().enter() else {
        return false;
    };
    let found = manager.run_discovery_manual().await;
    tracing::info!(count = found.len(), "Tray Plug & Play discovery completed");
    true
}

/// «Выход» из меню трея — так же, как `/api/shutdown`: приём команд закрывается, принятые
/// дожидаются, операции в полёте проверяются повторно. `Err` — остановка отклонена.
pub async fn tray_exit(
    manager: &DeviceManager,
    updater: &AutoUpdater,
    shutdown_tx: &watch::Sender<bool>,
) -> std::result::Result<(), &'static str> {
    updater.close_for_shutdown(manager).await?;
    let _ = shutdown_tx.send(true);
    Ok(())
}

/// On Windows, if the user double-clicked `openkkm-server.exe` in Explorer (not launched from an
/// existing PowerShell/CMD terminal), hide the attached console window so only the native tray icon
/// and Settings window are visible.
pub fn hide_console_if_standalone() {
    #[cfg(windows)]
    {
        #[allow(unsafe_code)]
        unsafe {
            use windows_sys::Win32::System::Console::{GetConsoleProcessList, GetConsoleWindow};
            use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};

            let mut pids = [0u32; 4];
            let count = GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32);
            if count == 1 {
                let hwnd = GetConsoleWindow();
                if hwnd != 0 {
                    ShowWindow(hwnd, SW_HIDE);
                }
            }
        }
    }
}

/// Spawn the native OS system tray icon on a dedicated OS thread.
/// Automatically removes the icon on graceful server shutdown.
pub fn spawn_tray(
    addr: std::net::SocketAddr,
    manager: Arc<DeviceManager>,
    updater: Arc<AutoUpdater>,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
) {
    #[cfg(windows)]
    {
        let rt_handle = tokio::runtime::Handle::current();
        std::thread::Builder::new()
            .name("openkkm-tray".to_string())
            .spawn(move || {
                win_tray::run_tray_loop(
                    addr,
                    manager,
                    updater,
                    rt_handle,
                    shutdown_tx,
                    shutdown_rx,
                );
            })
            .ok();
    }
    #[cfg(not(windows))]
    {
        let _ = (addr, manager, updater, shutdown_tx, shutdown_rx);
        tracing::debug!(
            "System tray runs natively on Windows; on Linux use Web UI at http://{addr}/"
        );
    }
}

/// Build a 32x32 ARGB Windows icon resource (`BITMAPINFOHEADER` + BGRA pixels + AND mask):
/// sleek sapphire-teal rounded tile with a white receipt glyph and green online badge.
pub fn build_tray_icon_dib() -> Vec<u8> {
    const W: i32 = 32;
    const H: i32 = 32;
    let mut buf = Vec::with_capacity(40 + (W * H * 4) as usize + (W * H / 8) as usize);

    // BITMAPINFOHEADER (40 bytes) — biHeight = 2 * H (XOR + AND masks)
    buf.extend_from_slice(&40u32.to_le_bytes()); // biSize
    buf.extend_from_slice(&W.to_le_bytes()); // biWidth
    buf.extend_from_slice(&(H * 2).to_le_bytes()); // biHeight
    buf.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    buf.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    buf.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    buf.extend_from_slice(&((W * H * 4) as u32).to_le_bytes()); // biSizeImage
    buf.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    buf.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    buf.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    buf.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    // Bottom-up BGRA pixels (y = 31 down to 0)
    for row in 0..H {
        let y = (H - 1) - row; // top-down y in [0..31]
        for x in 0..W {
            let (r, g, b, a) = render_icon_pixel(x, y);
            buf.push(b);
            buf.push(g);
            buf.push(r);
            buf.push(a);
        }
    }

    // 1-bit AND mask (32x32 bits = 128 bytes, all 0 since alpha channel controls transparency)
    buf.resize(buf.len() + ((W * H) / 8) as usize, 0);
    buf
}

/// Wrap the 32x32 ARGB tray icon DIB in a standard Windows `.ico` file container
/// (6-byte `ICONDIR` + 16-byte `ICONDIRENTRY` + DIB) for Desktop and Start Menu shortcuts.
pub fn build_windows_ico_bytes() -> Vec<u8> {
    let dib = build_tray_icon_dib();
    let mut ico = Vec::with_capacity(22 + dib.len());
    // ICONDIR
    ico.extend_from_slice(&0u16.to_le_bytes()); // idReserved = 0
    ico.extend_from_slice(&1u16.to_le_bytes()); // idType = 1 (ICO)
    ico.extend_from_slice(&1u16.to_le_bytes()); // idCount = 1
                                                // ICONDIRENTRY
    ico.push(32); // bWidth
    ico.push(32); // bHeight
    ico.push(0); // bColorCount
    ico.push(0); // bReserved
    ico.extend_from_slice(&1u16.to_le_bytes()); // wPlanes
    ico.extend_from_slice(&32u16.to_le_bytes()); // wBitCount
    ico.extend_from_slice(&(dib.len() as u32).to_le_bytes()); // dwBytesInRes
    ico.extend_from_slice(&22u32.to_le_bytes()); // dwImageOffset (6 + 16)
    ico.extend_from_slice(&dib);
    ico
}

fn render_icon_pixel(x: i32, y: i32) -> (u8, u8, u8, u8) {
    // Rounded square bounds [2..29], corner radius 7
    let in_rect = (2..=29).contains(&x) && (2..=29).contains(&y);
    let dx_corner = if x < 9 {
        9 - x
    } else if x > 22 {
        x - 22
    } else {
        0
    };
    let dy_corner = if y < 9 {
        9 - y
    } else if y > 22 {
        y - 22
    } else {
        0
    };
    let outside_round = dx_corner * dx_corner + dy_corner * dy_corner > 49;

    // Green online status dot centered at (25, 25), radius 4.6
    let gdx = x - 25;
    let gdy = y - 25;
    let gdist2 = gdx * gdx + gdy * gdy;
    if gdist2 <= 16 {
        return (34, 197, 94, 255); // #22c55e emerald dot
    }
    if gdist2 <= 25 && in_rect && !outside_round {
        return (15, 23, 42, 255); // crisp dark ring around online dot
    }

    if !in_rect || outside_round {
        return (0, 0, 0, 0);
    }

    // Crisp white receipt icon inside [9..22] x [7..24]
    let in_receipt = (9..=22).contains(&x) && (7..=23).contains(&y);
    if in_receipt {
        // Zig-zag bottom edge of receipt at y == 23
        if y == 23 && (x % 3 == 0) {
            // background shows through notch
        } else {
            // Receipt text lines at y=11, 15, 19
            let is_line = (y == 11 && (11..=20).contains(&x))
                || (y == 15 && (11..=19).contains(&x))
                || (y == 19 && (11..=17).contains(&x));
            if is_line {
                return (14, 116, 144, 255); // teal ink lines
            }
            return (248, 250, 252, 255); // bright receipt paper
        }
    }

    // Smooth sapphire-to-teal gradient background
    let t = ((x + y) as f32) / 62.0;
    let r = (14.0 + (2.0 - 14.0) * t).clamp(0.0, 255.0) as u8;
    let g = (165.0 + (132.0 - 165.0) * t).clamp(0.0, 255.0) as u8;
    let b = (233.0 + (168.0 - 233.0) * t).clamp(0.0, 255.0) as u8;
    (r, g, b, 255)
}

#[cfg(windows)]
mod win_tray {
    #![allow(unsafe_code)]

    use super::build_tray_icon_dib;
    use crate::browsers::open_settings_window;
    use crate::manager::DeviceManager;
    use crate::updater::AutoUpdater;
    use std::sync::{Arc, OnceLock};
    use tokio::sync::watch;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIconFromResourceEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
        MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow,
        SetMenuDefaultItem, TrackPopupMenu, TranslateMessage, LR_DEFAULTCOLOR, MB_ICONWARNING,
        MB_OK, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
        TPM_RIGHTBUTTON, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP,
        WM_RBUTTONUP, WM_USER, WNDCLASSW,
    };

    const WM_TRAYICON: u32 = WM_USER + 1;
    const CMD_OPEN_SETTINGS: usize = 1001;
    const CMD_OPEN_WIZARD: usize = 1002;
    const CMD_OPEN_SWAGGER: usize = 1003;
    const CMD_OPEN_DRIVERS: usize = 1004;
    const CMD_DISCOVER: usize = 1005;
    const CMD_PRINT_X: usize = 1006;
    const CMD_INFO: usize = 1007;
    const CMD_DEVELOPER: usize = 1008;
    const CMD_EXIT: usize = 1099;

    struct TrayContext {
        addr: std::net::SocketAddr,
        manager: Arc<DeviceManager>,
        updater: Arc<AutoUpdater>,
        rt: tokio::runtime::Handle,
        shutdown_tx: watch::Sender<bool>,
    }

    static TRAY_CTX: OnceLock<TrayContext> = OnceLock::new();

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn run_tray_loop(
        addr: std::net::SocketAddr,
        manager: Arc<DeviceManager>,
        updater: Arc<AutoUpdater>,
        rt: tokio::runtime::Handle,
        shutdown_tx: watch::Sender<bool>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) {
        let _ = TRAY_CTX.set(TrayContext {
            addr,
            manager,
            updater,
            rt: rt.clone(),
            shutdown_tx,
        });

        unsafe {
            let hinstance = GetModuleHandleW(std::ptr::null());
            let class_name = to_wide("OpenKKMTrayWindowClass");
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: 0,
                hCursor: 0,
                hbrBackground: 0,
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_name.as_ptr(),
            };
            RegisterClassW(&wc);

            let title = to_wide("OpenKKM Tray");
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                hinstance,
                std::ptr::null(),
            );
            if hwnd == 0 {
                tracing::warn!("Failed to create hidden Win32 tray window");
                return;
            }

            let dib = build_tray_icon_dib();
            let hicon = CreateIconFromResourceEx(
                dib.as_ptr(),
                dib.len() as u32,
                1,
                0x0003_0000,
                32,
                32,
                LR_DEFAULTCOLOR,
            );

            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = 1;
            nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
            nid.uCallbackMessage = WM_TRAYICON;
            nid.hIcon = hicon;

            let tip = format!(
                "OpenKKM v{} — порт {}",
                env!("CARGO_PKG_VERSION"),
                addr.port()
            );
            let tip_wide: Vec<u16> = tip.encode_utf16().collect();
            for (dst, src) in nid.szTip.iter_mut().zip(tip_wide.iter().take(127)) {
                *dst = *src;
            }

            if Shell_NotifyIconW(NIM_ADD, &nid) == 0 {
                tracing::warn!("Shell_NotifyIconW(NIM_ADD) returned 0");
            } else {
                tracing::info!("Native Windows system tray icon initialized");
            }

            // Close the tray message loop cleanly when the server shuts down
            let hwnd_val = hwnd;
            rt.spawn(async move {
                let _ = shutdown_rx.wait_for(|v| *v).await;
                PostMessageW(hwnd_val, WM_CLOSE, 0, 0);
            });

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, 0, 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            Shell_NotifyIconW(NIM_DELETE, &nid);
            if hicon != 0 {
                DestroyIcon(hicon);
            }
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_TRAYICON => {
                let event = (lparam & 0xFFFF) as u32;
                if event == WM_LBUTTONUP || event == WM_LBUTTONDBLCLK {
                    if let Some(ctx) = TRAY_CTX.get() {
                        open_settings_window(&format!("http://{}/", ctx.addr));
                    }
                } else if event == WM_RBUTTONUP {
                    show_context_menu(hwnd);
                }
                0
            }
            WM_COMMAND => {
                let cmd_id = wparam & 0xFFFF;
                handle_menu_command(cmd_id);
                0
            }
            WM_CLOSE => {
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    unsafe fn show_context_menu(hwnd: HWND) {
        let menu = CreatePopupMenu();
        if menu == 0 {
            return;
        }
        let Some(addr) = TRAY_CTX.get().map(|c| c.addr) else {
            return;
        };

        let items: &[(u32, usize, String)] = &[
            (
                MF_STRING,
                CMD_OPEN_SETTINGS,
                "Открыть настройки OpenKKM".to_string(),
            ),
            (
                MF_STRING,
                CMD_OPEN_WIZARD,
                "Мастер первичной настройки".to_string(),
            ),
            (
                MF_STRING,
                CMD_OPEN_SWAGGER,
                "Swagger — Документация API".to_string(),
            ),
            (
                MF_STRING,
                CMD_OPEN_DRIVERS,
                "Драйверы АТОЛ / INPAS".to_string(),
            ),
            (MF_SEPARATOR, 0, String::new()),
            (
                MF_STRING,
                CMD_DISCOVER,
                "Найти оборудование (Plug & Play)".to_string(),
            ),
            (MF_STRING, CMD_PRINT_X, "Напечатать X-отчёт".to_string()),
            (MF_SEPARATOR, 0, String::new()),
            (
                MF_STRING | MF_GRAYED,
                CMD_INFO,
                format!("OpenKKM v{} • {addr}", env!("CARGO_PKG_VERSION")),
            ),
            (
                MF_STRING,
                CMD_DEVELOPER,
                "Разработчик: Денис Матаков (mtkv.ru)".to_string(),
            ),
            (MF_STRING, CMD_EXIT, "Выход (Остановить сервер)".to_string()),
        ];

        for (flags, id, label) in items {
            if *flags == MF_SEPARATOR {
                AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            } else {
                let w = to_wide(label);
                AppendMenuW(menu, *flags, *id, w.as_ptr());
            }
        }
        SetMenuDefaultItem(menu, CMD_OPEN_SETTINGS as u32, 0);

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            0,
            hwnd,
            std::ptr::null(),
        );
        DestroyMenu(menu);
    }

    /// Окно с предупреждением (вызывается в отдельном потоке: окно модальное).
    fn show_warning(text: &str) {
        let body = to_wide(text);
        let title = to_wide("OpenKKM");
        unsafe {
            MessageBoxW(0, body.as_ptr(), title.as_ptr(), MB_OK | MB_ICONWARNING);
        }
    }

    fn handle_menu_command(cmd_id: usize) {
        let Some(ctx) = TRAY_CTX.get() else {
            return;
        };
        let addr = ctx.addr;
        match cmd_id {
            CMD_OPEN_SETTINGS => open_settings_window(&format!("http://{addr}/")),
            CMD_OPEN_WIZARD => open_settings_window(&format!("http://{addr}/setup")),
            CMD_OPEN_SWAGGER => open_settings_window(&format!("http://{addr}/swagger")),
            CMD_OPEN_DRIVERS => open_settings_window(&format!("http://{addr}/#drivers")),
            CMD_DISCOVER => {
                let mgr = ctx.manager.clone();
                let upd = ctx.updater.clone();
                ctx.rt.spawn(async move {
                    if !super::tray_discover(&mgr, &upd).await {
                        tracing::warn!(
                            "Поиск устройств из трея не запущен: {}",
                            upd.gate().refusal_message()
                        );
                    }
                });
            }
            CMD_PRINT_X => {
                let mgr = ctx.manager.clone();
                let upd = ctx.updater.clone();
                ctx.rt.spawn(async move {
                    let resp = super::tray_x_report(&mgr, &upd).await;
                    tracing::info!(status = ?resp.status, error = %resp.error, "Tray XReport executed");
                });
            }
            CMD_DEVELOPER => open_settings_window("https://mtkv.ru"),
            CMD_EXIT => {
                tracing::info!("Exit requested from Windows system tray");
                let mgr = ctx.manager.clone();
                let upd = ctx.updater.clone();
                let tx = ctx.shutdown_tx.clone();
                ctx.rt.spawn(async move {
                    if let Err(msg) = super::tray_exit(&mgr, &upd, &tx).await {
                        tracing::warn!(reason = msg, "Выход из трея отклонён");
                        std::thread::spawn(move || show_warning(msg));
                    }
                });
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn manager() -> std::result::Result<Arc<DeviceManager>, openkkm_core::OpenKkmError> {
        let mut cfg = openkkm_core::config::AppConfig::default();
        cfg.telemetry.enabled = false;
        cfg.server.data_dir = String::new();
        DeviceManager::new(cfg, None)
    }

    // Ревью: команды трея шли мимо барьера остановки и установки обновления.
    #[tokio::test]
    async fn tray_commands_respect_shutdown_gate() -> TestResult {
        let mgr = manager()?;
        let upd = AutoUpdater::new(Default::default());
        let (tx, rx) = watch::channel(false);
        assert!(tray_exit(&mgr, &upd, &tx).await.is_ok());
        assert!(*rx.borrow());
        let resp = tray_x_report(&mgr, &upd).await;
        assert_eq!(resp.status, ExecuteStatus::Error);
        assert!(resp.error.contains("останавливается"), "{}", resp.error);
        assert_eq!(
            resp.error_kind.as_deref(),
            Some(openkkm_core::api::ERROR_KIND_BUSY)
        );
        assert!(!tray_discover(&mgr, &upd).await);
        // Повторный выход не проходит: остановка уже идёт.
        assert!(tray_exit(&mgr, &upd, &tx).await.is_err());
        mgr.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn tray_exit_waits_for_accepted_command() -> TestResult {
        let mgr = manager()?;
        let upd = AutoUpdater::new(Default::default());
        let (tx, rx) = watch::channel(false);
        let permit = upd.gate().enter();
        assert!(permit.is_some());
        let release = async {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            assert!(!*rx.borrow(), "остановка до завершения принятой команды");
            drop(permit);
        };
        let (res, ()) = tokio::join!(tray_exit(&mgr, &upd, &tx), release);
        assert!(res.is_ok());
        assert!(*rx.borrow());
        mgr.shutdown_all().await;
        Ok(())
    }

    #[test]
    fn tray_icon_dib_has_valid_win32_dimensions() {
        let dib = build_tray_icon_dib();
        // 40-byte BITMAPINFOHEADER + 32*32*4 BGRA + 32*32/8 AND mask = 4264 bytes
        assert_eq!(dib.len(), 40 + 4096 + 128);
        assert_eq!(u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]), 40);
    }

    #[test]
    fn builds_valid_windows_ico_container() {
        let dib = build_tray_icon_dib();
        let ico = build_windows_ico_bytes();
        assert_eq!(ico.len(), 22 + dib.len());
        assert_eq!(&ico[0..6], &[0, 0, 1, 0, 1, 0]);
        assert_eq!(ico[6], 32);
        assert_eq!(ico[7], 32);
        let declared_len = u32::from_le_bytes([ico[14], ico[15], ico[16], ico[17]]) as usize;
        let offset = u32::from_le_bytes([ico[18], ico[19], ico[20], ico[21]]) as usize;
        assert_eq!(declared_len, dib.len());
        assert_eq!(offset, 22);
    }
}
