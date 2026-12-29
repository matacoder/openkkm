//! Direct bridge to an already-installed official Windows `INPAS DualConnector` library
//! (`C:\Program Files (x86)\INPAS\DualConnector\DualConnector.dll`).
//!
//! Why this matters for 1-click Plug & Play on Russian retail POS PCs:
//! Most USB-only INPAS/PAX terminals (e.g. PAX S300) do not have their own Ethernet port and
//! tunnel bank host TCP traffic through the PC using `DualConnector.dll` (installed and
//! pre-configured by the bank's technician with the terminal's COM port and host-proxy).
//!
//! Running `DualConnector.DCLink` + `DualConnector.SAPacket` inside an isolated hidden
//! Windows PowerShell (.NET Framework) worker process:
//! - works seamlessly from 64-bit `openkkm-server.exe` against 32-bit `Program Files (x86)\...\DualConnector.dll`
//!   (auto-selects 32-bit `SysWOW64\WindowsPowerShell` and falls back to 64-bit if needed);
//! - passes all request data strictly via UTF-8 `stdin` JSON (zero command-line interpolation);
//! - guarantees `FreeResources()` in `finally` and hard process kill on timeout so a stuck DLL
//!   can never freeze or crash `openkkm-server.exe`.

use crate::protocol::{ops, tags, validate_reply, SmartSaleMessage};
use openkkm_core::acquiring_actions as actions;
use openkkm_core::{OpenKkmError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

const INSTALLATIONS: [&str; 2] = [
    r"C:\Program Files (x86)\INPAS\DualConnector\DualConnector.dll",
    r"C:\Program Files\INPAS\DualConnector\DualConnector.dll",
];

fn trusted_path(path: &str) -> Option<PathBuf> {
    // Не обращаемся к UNC, относительным путям и пользовательским каталогам.
    let fixed = INSTALLATIONS
        .iter()
        .find(|p| p.eq_ignore_ascii_case(path))?;
    let file = PathBuf::from(fixed);
    if !file.is_file()
        || !file
            .canonicalize()
            .ok()?
            .to_string_lossy()
            .eq_ignore_ascii_case(&format!(r"\\?\{fixed}"))
    {
        return None;
    }
    Some(file)
}

pub fn find_installed_dualconnector_dll() -> Option<PathBuf> {
    INSTALLATIONS.into_iter().find_map(trusted_path)
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Serialize)]
struct BridgeRequest {
    dll_path: String,
    timeout_ms: u32,
    fields: BTreeMap<String, String>,
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Deserialize)]
struct BridgeResponse {
    ok: bool,
    code: i32,
    #[serde(default)]
    stage: String,
    #[serde(default)]
    bad_image_format: bool,
    #[serde(default)]
    fields: BTreeMap<String, String>,
    /// Версия PowerShell моста (`$PSVersionTable.PSVersion`), если мост её сообщил.
    #[serde(default)]
    ps: Option<serde_json::Value>,
    /// Версия среды CLR моста (`[Environment]::Version`).
    #[serde(default)]
    clr: Option<serde_json::Value>,
    /// Размер указателя процесса моста (`[IntPtr]::Size`): 4 — x86, 8 — x64.
    #[serde(default)]
    ptr: Option<u8>,
}

/// Технические сведения о последнем запуске моста DualConnector.dll — для обезличенного
/// диагностического снимка телеметрии. Не содержит полей SAPacket, путей и данных карты.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BridgeTrace {
    /// Этап, на котором мост завершился: `trust`, `load`, `init`, `fields`, `exchange`,
    /// `bridge`, `input` или сбой процесса моста `worker_*`.
    pub stage: String,
    /// Код возврата `InitResources`/`Exchange` (`-1` — не дошли до вызова).
    pub code: i32,
    /// Загрузка DLL не удалась из-за разрядности (`BadImageFormatException`).
    pub bad_image_format: bool,
    /// Использован 32-разрядный PowerShell (`SysWOW64`); `None` — неизвестно.
    pub powershell_x86: Option<bool>,
    /// Загрузка повторялась в PowerShell другой разрядности.
    pub bitness_retry: bool,
    /// Числа версии PowerShell моста (`Major`, `Minor`, `Build`, `Revision`).
    pub ps_version: Option<Vec<u32>>,
    /// Числа версии CLR моста.
    pub clr_version: Option<Vec<u32>>,
    /// Размер указателя процесса моста.
    pub ptr_size: Option<u8>,
}

/// Числа версии из ответа моста: массив из 1–4 неотрицательных целых (`System.Version`).
/// Неопределённые последние части (`-1`) отбрасываются; строки, вложенные значения,
/// отрицательные числа в середине и числа больше `u32` не принимаются.
pub fn version_numbers(v: &serde_json::Value) -> Option<Vec<u32>> {
    let items = v.as_array()?;
    if items.is_empty() || items.len() > 4 {
        return None;
    }
    let nums: Vec<i64> = items
        .iter()
        .map(serde_json::Value::as_i64)
        .collect::<Option<_>>()?;
    let defined = nums.iter().rposition(|n| *n >= 0)? + 1;
    nums[..defined]
        .iter()
        .map(|n| u32::try_from(*n).ok())
        .collect()
}

static LAST_BRIDGE_TRACE: std::sync::Mutex<Option<BridgeTrace>> = std::sync::Mutex::new(None);

/// Сведения о последнем запуске моста DualConnector.dll в этом процессе.
pub fn last_bridge_trace() -> Option<BridgeTrace> {
    LAST_BRIDGE_TRACE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

#[cfg_attr(not(windows), allow(dead_code))]
fn record_bridge_trace(trace: BridgeTrace) {
    *LAST_BRIDGE_TRACE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(trace);
}

#[cfg_attr(not(windows), allow(dead_code))]
fn is_syswow_powershell(ps_exe: &Path) -> bool {
    ps_exe
        .to_string_lossy()
        .to_ascii_lowercase()
        .contains("syswow64")
}

#[cfg_attr(not(windows), allow(dead_code))]
fn trace_from_response(resp: &BridgeResponse, ps_exe: &Path, bitness_retry: bool) -> BridgeTrace {
    BridgeTrace {
        stage: resp.stage.clone(),
        code: resp.code,
        bad_image_format: resp.bad_image_format,
        powershell_x86: Some(is_syswow_powershell(ps_exe)),
        bitness_retry,
        ps_version: resp.ps.as_ref().and_then(version_numbers),
        clr_version: resp.clr.as_ref().and_then(version_numbers),
        ptr_size: resp.ptr,
    }
}

/// Static PowerShell + embedded C# bridge script.
/// Receives `BridgeRequest` JSON on UTF-8 `stdin` and writes `BridgeResponse` JSON on UTF-8 `stdout`.
/// Never interpolates untrusted values into script source!
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
const DC_BRIDGE_PS_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
[Console]::InputEncoding = New-Object System.Text.UTF8Encoding($false)
[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false)

$raw = [Console]::In.ReadToEnd()
if ([string]::IsNullOrWhiteSpace($raw)) {
    [Console]::Out.Write('{"ok":false,"stage":"input","code":-1}')
    exit 0
}

$req = $raw | ConvertFrom-Json
$dllPath = [string]$req.dll_path
$dllDir = Split-Path -Parent $dllPath
try {
    $allowed = @(
        'C:\Program Files (x86)\INPAS\DualConnector\DualConnector.dll',
        'C:\Program Files\INPAS\DualConnector\DualConnector.dll'
    )
    if ($allowed -notcontains $dllPath) { throw 'path' }
    # Проверяем отсутствие символических ссылок/junction на пути к официальной папке INPAS.
    $item = Get-Item -LiteralPath $dllPath -Force
    while ($item -and $item.FullName.Length -gt 3) {
        if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'link' }
        if ($item.PSIsContainer) { $item = $item.Parent } else { $item = $item.Directory }
    }
    $lock = [IO.File]::Open($dllPath,'Open','Read','Read')
    # Опциональная строгая проверка отпечатка сертификата издателя (если администратор задал OPENKKM_INPAS_SIGNER).
    $pin = [Environment]::GetEnvironmentVariable('OPENKKM_INPAS_SIGNER','Machine')
    if ([string]::IsNullOrWhiteSpace($pin)) { $pin = $env:OPENKKM_INPAS_SIGNER }
    if (-not [string]::IsNullOrWhiteSpace($pin)) {
        if ($pin -notmatch '^[0-9a-fA-F]{40}$') { throw 'pin' }
        $sig = Get-AuthenticodeSignature -LiteralPath $dllPath
        if ($sig.Status -ne 'Valid' -or $sig.SignerCertificate.Thumbprint -ne $pin) { throw 'signature' }
    }
} catch {
    [Console]::Out.Write('{"ok":false,"stage":"trust","code":-1}')
    exit 0
}

Set-Location -LiteralPath $dllDir
[Environment]::CurrentDirectory = $dllDir

$cs = @'
using System;
using System.Collections.Generic;
using System.IO;
using System.Reflection;

public static class OpenKkmDcBridge {
    public static Dictionary<string, object> Execute(string dllPath, int timeoutMs, Dictionary<string, string> inFields) {
        var result = new Dictionary<string, object>();
        var outFields = new Dictionary<string, string>();
        result["ok"] = false;
        result["code"] = -1;
        result["stage"] = "load";
        result["bad_image_format"] = false;
        result["fields"] = outFields;

        try {
            Assembly asm;
            try {
                asm = Assembly.LoadFrom(dllPath);
            } catch (BadImageFormatException) {
                result["bad_image_format"] = true;

                return result;
            }

            Type linkType = asm.GetType("DualConnector.DCLink", false);
            Type packetType = asm.GetType("DualConnector.SAPacket", false);
            Type ipacketType = asm.GetType("DualConnector.ISAPacket", false) ?? packetType;
            if (linkType == null || packetType == null) {
                return result;
            }

            object dclink = Activator.CreateInstance(linkType);
            result["stage"] = "init";
            try {
                object query = Activator.CreateInstance(packetType);
                object response = Activator.CreateInstance(packetType);
                MethodInfo initMethod = linkType.GetMethod("InitResources");
                if (initMethod == null) throw new MissingMethodException();
                int initCode = Convert.ToInt32(initMethod.Invoke(dclink, null));
                if (initCode != 0) {
                    result["code"] = initCode;
                    return result;
                }
                result["stage"] = "fields";
                ApplyInputFields(ipacketType, query, inFields);


                MethodInfo exMethod = FindExchangeMethod(linkType);
                if (exMethod == null) {
                    return result;
                }

                ParameterInfo[] ps = exMethod.GetParameters();
                object[] invokeArgs;
                if (ps.Length == 3) {
                    invokeArgs = new object[] { query, response, timeoutMs };
                } else if (ps.Length == 2) {
                    invokeArgs = new object[] { query, response };
                } else {
                    return result;
                }

                result["stage"] = "exchange";
                object exRes = exMethod.Invoke(dclink, invokeArgs);
                int exCode = Convert.ToInt32(exRes);
                object outPacket = invokeArgs[1] ?? response;

                ExtractOutputFields(ipacketType, outPacket, outFields);
                result["code"] = exCode;
                if (exCode != 0) {
                    result["ok"] = false;
                } else {
                    result["ok"] = true;
                }
                return result;
            } finally {
                try {
                    MethodInfo freeMethod = linkType.GetMethod("FreeResources");
                    if (freeMethod != null) freeMethod.Invoke(dclink, null);
                } catch {}
                try {
                    IDisposable disp = dclink as IDisposable;
                    if (disp != null) disp.Dispose();
                } catch {}
            }
        } catch (Exception) { return result; }
    }

    private static MethodInfo FindExchangeMethod(Type linkType) {
        MethodInfo fallback = null;
        foreach (MethodInfo m in linkType.GetMethods()) {
            if (m.Name != "Exchange") continue;
            var ps = m.GetParameters();
            if (ps.Length == 3) return m;
            if (ps.Length == 2) fallback = m;
        }
        return fallback;
    }

    private static void SetProp(Type t, object obj, string propName, string val) {
        PropertyInfo p = t.GetProperty(propName);
        if (p == null || !p.CanWrite) throw new MissingMemberException();
        Type pt = p.PropertyType;
        if (pt != typeof(string) && pt != typeof(int) && pt != typeof(long)) throw new InvalidCastException();
        p.SetValue(obj, Convert.ChangeType(val, pt, System.Globalization.CultureInfo.InvariantCulture), null);
    }

    private static void ApplyInputFields(Type t, object q, Dictionary<string, string> f) {
        var map = new Dictionary<string, string> {
            {"0", "Amount"},
            {"1", "AdditionalAmount"},
            {"4", "CurrencyCode"},
            {"13", "AuthorizationCode"},
            {"14", "ReferenceNumber"},
            {"21", "TerminalDateTime"},
            {"89", "ModelNo"},
            {"108", "ReceiptNumber"},
            {"25", "OperationCode"},
            {"26", "TerminalTrxID"},
            {"27", "TerminalID"},
            {"64", "CommandMode"},
            {"65", "CommandMode2"},
            {"86", "AdditionalData"}
        };
        foreach (var kv in f) SetProp(t, q, map[kv.Key], kv.Value);
    }

    private static void ReadProp(Type t, object obj, string propName, string tagKey, Dictionary<string, string> dst) {
        PropertyInfo p = t.GetProperty(propName);
        if (p == null || !p.CanRead) return;
        object v = p.GetValue(obj, null);
        if (v == null || (v is int && (int)v == -1)) return;
        string s = Convert.ToString(v, System.Globalization.CultureInfo.InvariantCulture);
        if (!string.IsNullOrEmpty(s)) dst[tagKey] = s;
    }

    private static void ExtractOutputFields(Type t, object resp, Dictionary<string, string> dst) {
        if (resp == null) return;
        Type actual = t;
        var map = new Dictionary<string, string> {
            {"0", "Amount"},
            {"1", "AdditionalAmount"},
            {"4", "CurrencyCode"},
            {"6", "DateTimeHost"},
            {"10", "PAN"},
            {"11", "CardExpiryDate"},
            {"13", "AuthorizationCode"},
            {"14", "ReferenceNumber"},
            {"15", "ResponseCodeHost"},
            {"19", "TextResponse"},
            {"21", "TerminalDateTime"},
            {"23", "TrxID"},
            {"25", "OperationCode"},
            {"26", "TerminalTrxID"},
            {"27", "TerminalID"},
            {"28", "MerchantID"},
            {"29", "DebitAmount"},
            {"30", "DebitCount"},
            {"31", "CreditAmount"},
            {"32", "CreditCount"},
            {"39", "Status"},
            {"49", "VoidDebitAmount"},
            {"50", "VoidDebitCount"},
            {"51", "VoidCreditAmount"},
            {"52", "VoidCreditCount"},
            {"63", "DeviceSerNumber"},
            {"64", "CommandMode"},
            {"65", "CommandMode2"},
            {"67", "CommandResult"},
            {"83", "Acquirer"},
            {"86", "AdditionalData"},
            {"108", "ReceiptNumber"},
            {"90", "ReceiptData"}
        };
        foreach (var kv in map) {
            ReadProp(actual, resp, kv.Value, kv.Key, dst);
        }
    }
}
'@

try {
    if (-not ('OpenKkmDcBridge' -as [type])) {
        Add-Type -TypeDefinition $cs -Language CSharp | Out-Null
    }
    $inDict = New-Object 'System.Collections.Generic.Dictionary[string,string]'
    if ($req.fields) {
        foreach ($prop in $req.fields.PSObject.Properties) {
            $inDict[$prop.Name] = [string]$prop.Value
        }
    }
    $res = [OpenKkmDcBridge]::Execute($dllPath, [int]$req.timeout_ms, $inDict)
    try {
        $okkPsVer = $PSVersionTable.PSVersion; $res['ps'] = @($okkPsVer.Major, $okkPsVer.Minor, $okkPsVer.Build, $okkPsVer.Revision)
        $okkClrVer = [Environment]::Version; $res['clr'] = @($okkClrVer.Major, $okkClrVer.Minor, $okkClrVer.Build, $okkClrVer.Revision)
        $res['ptr'] = [IntPtr]::Size
    } catch {}
    [Console]::Out.Write(($res | ConvertTo-Json -Depth 4 -Compress))
} catch {
    $errResp = @{ ok = $false; stage = 'bridge'; code = -1 } | ConvertTo-Json -Compress
    [Console]::Out.Write($errResp)
}
"#;

/// Client invoking the official installed `INPAS DualConnector.dll` on Windows.
pub struct DualConnectorDllClient {
    dll_path: PathBuf,
}

// Мост PowerShell используется только на Windows; на других ОС часть методов нужна лишь тестам.
#[cfg_attr(not(windows), allow(dead_code))]
impl DualConnectorDllClient {
    pub fn new(dll_path: Option<String>) -> Result<Self> {
        let resolved = match dll_path.filter(|s| !s.trim().is_empty()) {
            Some(p) => trusted_path(&p).ok_or_else(|| OpenKkmError::DeviceNotFound("Недоверенный путь DualConnector.dll".into()))?,
            None => find_installed_dualconnector_dll().ok_or_else(|| {
                OpenKkmError::DeviceNotFound(
                    "Не найден установленный INPAS DualConnector.dll (проверены C:\\Program Files (x86)\\INPAS\\DualConnector\\DualConnector.dll и стандартные папки)".to_string(),
                )
            })?,
        };
        Ok(Self { dll_path: resolved })
    }

    pub fn dll_path(&self) -> &Path {
        &self.dll_path
    }

    pub fn endpoint(&self) -> String {
        format!("dualconnector-dll://{}", self.dll_path.display())
    }

    pub async fn probe_terminal(&self, timeout: Duration) -> Result<String> {
        let mut ping = SmartSaleMessage::new();
        ping.set_str(tags::OPERATION_CODE, ops::TEST_LINK);
        let reply = self.exchange(&ping, timeout).await?;
        if [tags::STATUS, tags::COMMAND_RESULT, tags::RESPONSE_CODE_HOST]
            .iter()
            .any(|&tag| reply.get_str(tag).is_some_and(|s| !s.trim().is_empty()))
            && crate::InpasDriver::is_reply_approved(ops::TEST_LINK, &reply)
            && reply.get_str(tags::OPERATION_CODE).as_deref() == Some(ops::TEST_LINK)
            && reply.get_str(tags::COMMAND_RESULT).is_none_or(|v| v == "0")
        {
            if let Some(tid) = reply
                .get_str(tags::TERMINAL_ID)
                .filter(|s| !s.trim().is_empty() && s != "00000001")
            {
                return Ok(tid);
            }
        }
        Err(OpenKkmError::DeviceNotFound(
            "Не подтверждён TerminalID INPAS".into(),
        ))
    }

    /// Encode a PowerShell script as UTF-16LE base64 for `-EncodedCommand`.
    #[cfg(any(windows, test))]
    fn encode_ps_command(script: &str) -> String {
        use base64::Engine;
        let mut utf16 = Vec::with_capacity(script.len() * 2);
        for unit in script.encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        base64::engine::general_purpose::STANDARD.encode(utf16)
    }

    fn build_bridge_request(&self, msg: &SmartSaleMessage, timeout: Duration) -> BridgeRequest {
        let mut fields = BTreeMap::new();
        for &tag in msg.fields.keys() {
            if let Some(val) = msg.get_str(tag) {
                if !val.trim().is_empty() {
                    fields.insert(tag.to_string(), val);
                }
            }
        }
        BridgeRequest {
            dll_path: self.dll_path.display().to_string(),
            timeout_ms: timeout.as_millis().clamp(5_000, 300_000) as u32,
            fields,
        }
    }

    fn parse_bridge_response(
        req: &SmartSaleMessage,
        resp: BridgeResponse,
        is_financial: bool,
    ) -> Result<SmartSaleMessage> {
        let op = req.get_str(tags::OPERATION_CODE).unwrap_or_default();
        let before = matches!(
            resp.stage.as_str(),
            "trust" | "load" | "init" | "fields" | "input"
        );
        let failure = || {
            let field = |key: &str| resp.fields.get(key).map(|v| v.trim());
            let stage = match resp.stage.as_str() {
                "trust" => "доверие к DLL",
                "load" => "загрузка",
                "init" => "инициализация",
                "fields" => "поля SAPacket",
                "exchange" => "обмен",
                _ => "мост",
            };
            // Код `InitResources`/`Exchange` — по таблице ошибок DualConnector SDK.
            let decoded = matches!(resp.stage.as_str(), "init" | "exchange")
                .then(|| {
                    let code = resp.code.to_string();
                    actions::dualconnector_error_known(&code)
                        .map(|desc| (desc, actions::dualconnector_actions(&code)))
                })
                .flatten();
            if is_financial && !before {
                let err = Self::uncertain_diag(
                    &op,
                    if resp.stage == "exchange" {
                        "exchange"
                    } else {
                        "bridge"
                    },
                    Some(resp.code),
                    field("39"),
                    field("15"),
                    field("67"),
                );
                // Пояснение о сверке остаётся первым; расшифровка и порядок действий — после.
                match (decoded, err) {
                    (Some((desc, steps)), OpenKkmError::Indeterminate(text)) => {
                        let text = format!("{text} Причина: {desc}");
                        OpenKkmError::Indeterminate(match steps {
                            Some(steps) => actions::append_actions(&text, steps),
                            None => text,
                        })
                    }
                    (_, err) => err,
                }
            } else {
                let text = format!("INPAS: {stage}, код {}", resp.code);
                let message = match decoded {
                    Some((desc, Some(steps))) => {
                        actions::append_actions(&format!("{text} — {desc}"), steps)
                    }
                    Some((desc, None)) => format!("{text} — {desc}"),
                    None => text,
                };
                OpenKkmError::Protocol {
                    protocol: "INPAS-DC-DLL".into(),
                    message,
                }
            }
        };
        if resp.stage != "exchange"
            || resp.bad_image_format
            || (!is_financial && (!resp.ok || resp.code != 0))
        {
            return Err(failure());
        }
        let mut out = SmartSaleMessage::new();
        for (k, v) in &resp.fields {
            let tag = k.parse::<u8>().map_err(|_| failure())?;
            if &tag.to_string() != k {
                return Err(failure());
            }
            out.set_str(tag, v);
        }
        if out.fields.is_empty() {
            return Err(failure());
        }
        validate_reply(req, &out).map_err(|e| if is_financial { failure() } else { e })?;
        if is_financial {
            use crate::protocol::{
                classify_financial_reply, classify_operation_reply, FinancialOutcome,
            };
            // Та же классификация, что у SA-протокола и DualConnector HTTP (оплата, возврат,
            // отмена — по правилам финансовой операции, сверка — по правилам сверки).
            // Прочие коды операций — как финансовые: неизвестный исход не считается отказом.
            let outcome = classify_operation_reply(&op, &out)
                .unwrap_or_else(|| classify_financial_reply(&out));
            let approved = resp.ok && resp.code == 0 && outcome == FinancialOutcome::Approved;
            // При отмене и отказе терминал может заполнить SAPacket даже при ошибке Exchange.
            let clear_decline = outcome == FinancialOutcome::Declined;
            if !approved && !clear_decline {
                return Err(failure());
            }
        }
        Ok(out)
    }

    fn uncertain_diag(
        op: &str,
        stage: &str,
        code: Option<i32>,
        status: Option<&str>,
        host: Option<&str>,
        cmd_res: Option<&str>,
    ) -> OpenKkmError {
        fn safe(value: Option<&str>) -> &str {
            value
                .filter(|v| {
                    (1..=8).contains(&v.len())
                        && v.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                })
                .unwrap_or("-")
        }
        let op = safe(Some(op));
        let diag = match code {
            Some(ex) => format!(
                "stage={stage}, ex={ex}, st={}, host={}, cr={}",
                safe(status),
                safe(host),
                safe(cmd_res)
            ),
            None => format!("stage={stage}"),
        };
        OpenKkmError::Indeterminate(format!("INPAS: результат операции {op} неизвестен. Не повторяйте операцию до сверки с терминалом ({diag})."))
    }

    fn retry_load(resp: &BridgeResponse) -> bool {
        !resp.ok && resp.bad_image_format && resp.stage == "load" && resp.fields.is_empty()
    }

    #[cfg(windows)]
    async fn run_ps_worker(
        ps_exe: &Path,
        payload_json: &[u8],
        hard_timeout: Duration,
        financial_op: Option<&str>,
    ) -> Result<BridgeResponse> {
        use tokio::io::AsyncWriteExt;
        use tokio::process::Command;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let encoded = Self::encode_ps_command(
            &DC_BRIDGE_PS_SCRIPT
                .lines()
                .map(str::trim)
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let mut cmd = Command::new(ps_exe);
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
            &encoded,
        ])
        .current_dir(r"C:\Windows\System32")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .creation_flags(CREATE_NO_WINDOW);

        let worker_error = |stage: &'static str| {
            record_bridge_trace(BridgeTrace {
                stage: stage.to_string(),
                code: -1,
                powershell_x86: Some(is_syswow_powershell(ps_exe)),
                ..BridgeTrace::default()
            });
            match financial_op {
                Some(op) => Self::uncertain_diag(op, stage, None, None, None, None),
                None => OpenKkmError::Protocol {
                    protocol: "INPAS-DC-DLL".into(),
                    message: format!("Сбой моста INPAS (stage={stage})"),
                },
            }
        };
        let mut child = cmd.spawn().map_err(|_| worker_error("worker_spawn"))?;
        let failed = || worker_error("worker_io");
        let result = tokio::time::timeout(hard_timeout, async {
            let mut stdin = child.stdin.take().ok_or_else(failed)?;
            stdin.write_all(payload_json).await.map_err(|_| failed())?;
            stdin.shutdown().await.map_err(|_| failed())?;
            drop(stdin);
            // Читаем stdout до EOF целиком (сверх лимита — отбрасываем), чтобы мост не
            // блокировался на записи в заполненный канал до жёсткого тайм-аута.
            let mut pipe = child.stdout.take().ok_or_else(failed)?;
            let (stdout, overflow) = read_capped(&mut pipe, BRIDGE_STDOUT_LIMIT)
                .await
                .map_err(|_| failed())?;
            if overflow {
                return Err(worker_error("worker_output_too_large"));
            }
            if !child.wait().await.map_err(|_| failed())?.success() {
                return Err(worker_error("worker_exit"));
            }
            serde_json::from_slice(&stdout).map_err(|_| worker_error("worker_json"))
        })
        .await;
        let error = match result {
            Ok(Ok(response)) => return Ok(response),
            Ok(Err(error)) => error,
            Err(_) => worker_error("worker_timeout"),
        };
        let _ = child.start_kill();
        let _ = child.wait().await;
        Err(error)
    }

    #[cfg(windows)]
    fn select_powershell_candidates(&self) -> Vec<PathBuf> {
        let syswow = PathBuf::from(r"C:\Windows\SysWOW64\WindowsPowerShell\v1.0\powershell.exe");
        let sys32 = PathBuf::from(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");
        let is_x86_dir = self
            .dll_path
            .to_string_lossy()
            .to_ascii_lowercase()
            .contains("program files (x86)");

        let mut list = Vec::new();
        if is_x86_dir {
            if syswow.is_file() {
                list.push(syswow);
            }
            if sys32.is_file() {
                list.push(sys32);
            }
        } else {
            if sys32.is_file() {
                list.push(sys32);
            }
            if syswow.is_file() {
                list.push(syswow);
            }
        }
        list
    }

    pub async fn exchange(
        &self,
        msg: &SmartSaleMessage,
        timeout: Duration,
    ) -> Result<SmartSaleMessage> {
        let req_op = msg.get_str(tags::OPERATION_CODE).unwrap_or_default();
        let is_financial = !matches!(req_op.as_str(), ops::SERVICE | ops::TEST_LINK);
        #[cfg(not(windows))]
        {
            let _ = (timeout, is_financial);
            Err(OpenKkmError::UnsupportedCommand(
                "INPAS DualConnector.dll поддерживается только на Windows".to_string(),
            ))
        }

        #[cfg(windows)]
        {
            let bridge_req = self.build_bridge_request(msg, timeout);
            let payload_json = serde_json::to_vec(&bridge_req)
                .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
            let hard_timeout =
                Duration::from_millis(u64::from(bridge_req.timeout_ms)) + Duration::from_secs(12);

            let deadline = tokio::time::Instant::now() + hard_timeout;
            let candidates = self.select_powershell_candidates();
            let mut last_resp: Option<BridgeResponse> = None;
            for (idx, ps_exe) in candidates.iter().enumerate() {
                let resp = Self::run_ps_worker(
                    ps_exe,
                    &payload_json,
                    deadline.saturating_duration_since(tokio::time::Instant::now()),
                    is_financial.then_some(req_op.as_str()),
                )
                .await?;
                record_bridge_trace(trace_from_response(&resp, ps_exe, idx > 0));
                if Self::retry_load(&resp) && idx + 1 < candidates.len() {
                    tracing::info!(
                        ps = %ps_exe.display(),
                        "Разрядность DualConnector.dll не совпала, повторяем загрузку в PowerShell другой разрядности"
                    );
                    last_resp = Some(resp);
                    continue;
                }
                return Self::parse_bridge_response(msg, resp, is_financial);
            }

            match last_resp {
                Some(r) => Self::parse_bridge_response(msg, r, is_financial),
                None => Err(OpenKkmError::Internal(
                    "Не удалось запустить PowerShell для DualConnector.dll".to_string(),
                )),
            }
        }
    }
}

#[cfg(test)]
impl DualConnectorDllClient {
    /// Для тестов: разбор ответа моста, как после `exchange`, — обмен завершён с кодом
    /// `code` (0 — успешно), SAPacket содержит поля `reply`.
    pub(crate) fn parse_exchange_reply_for_test(
        req: &SmartSaleMessage,
        code: i32,
        reply: &SmartSaleMessage,
    ) -> Result<SmartSaleMessage> {
        let op = req.get_str(tags::OPERATION_CODE).unwrap_or_default();
        let fields = reply
            .fields
            .keys()
            .filter_map(|&tag| reply.get_str(tag).map(|v| (tag.to_string(), v)))
            .collect();
        Self::parse_bridge_response(
            req,
            BridgeResponse {
                ok: code == 0,
                code,
                stage: "exchange".into(),
                bad_image_format: false,
                fields,
                ps: None,
                clr: None,
                ptr: None,
            },
            !matches!(op.as_str(), ops::SERVICE | ops::TEST_LINK),
        )
    }
}

/// Предел размера JSON-ответа моста DualConnector.
#[cfg_attr(not(windows), allow(dead_code))]
const BRIDGE_STDOUT_LIMIT: usize = 4 * 1024 * 1024;

/// Читает поток до EOF, сохраняя не более `cap` байт; остальное вычитывается и отбрасывается,
/// чтобы процесс-источник никогда не блокировался на записи. Возвращает данные и признак переполнения.
#[cfg_attr(not(windows), allow(dead_code))]
async fn read_capped<R>(reader: &mut R, cap: usize) -> std::io::Result<(Vec<u8>, bool)>
where
    R: tokio::io::AsyncRead + Unpin + ?Sized,
{
    use tokio::io::AsyncReadExt;
    let mut out = Vec::new();
    let mut overflow = false;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        let room = cap.saturating_sub(out.len());
        if n > room {
            overflow = true;
        }
        out.extend_from_slice(&buf[..n.min(room)]);
    }
    Ok((out, overflow))
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn bridge_stdout_is_drained_past_limit_without_blocking() -> std::io::Result<()> {
        let big = vec![b'x'; 5 * 1024 * 1024];
        let mut reader: &[u8] = &big;
        let (data, overflow) = super::read_capped(&mut reader, 4 * 1024 * 1024).await?;
        assert!(overflow);
        assert_eq!(data.len(), 4 * 1024 * 1024);
        assert!(reader.is_empty(), "поток должен быть вычитан до конца");

        // Писатель в канал ограниченной ёмкости завершается, только если его читают до EOF.
        let (mut w, mut r) = tokio::io::duplex(1024);
        let writer = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let chunk = [b'y'; 1024];
            for _ in 0..(6 * 1024) {
                if w.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        });
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            super::read_capped(&mut r, 4 * 1024 * 1024),
        )
        .await;
        assert!(matches!(res, Ok(Ok((_, true)))));
        let _ = writer.await;
        Ok(())
    }

    use super::*;

    #[test]
    fn rejects_arbitrary_paths_and_post_exchange_retries() {
        for p in [
            r"C:\Temp\DualConnector.dll",
            r"\\host\share\DualConnector.dll",
            "DualConnector.dll",
        ] {
            assert!(DualConnectorDllClient::new(Some(p.into())).is_err());
        }
        let mut req = SmartSaleMessage::new();
        req.set_str(tags::OPERATION_CODE, ops::SALE);
        for (stage, status, host, ok) in [
            ("exchange", "1", "00", false),
            ("exchange", "17", "00", false),
            ("exchange", "1", "51", true),
            ("exchange", "16", "00", true),
            ("bridge", "0", "", false),
        ] {
            let resp = BridgeResponse {
                stage: stage.into(),
                ok,
                code: if ok { 0 } else { -1 },
                bad_image_format: !ok,
                fields: BTreeMap::from([
                    ("25".into(), "1".into()),
                    ("39".into(), status.into()),
                    ("15".into(), host.into()),
                    ("19".into(), "4276111122223333".into()),
                ]),
                ps: None,
                clr: None,
                ptr: None,
            };
            assert!(!DualConnectorDllClient::retry_load(&resp));
            assert!(
                matches!(DualConnectorDllClient::parse_bridge_response(&req,resp,true),Err(OpenKkmError::Indeterminate(s)) if !s.contains("4276111122223333"))
            );
        }
    }

    #[test]
    fn only_load_failure_can_retry_and_incomplete_success_is_invalid() {
        let response = serde_json::from_str::<BridgeResponse>(
            r#"{"stage":"load","bad_image_format":true,"ok":false,"code":-1}"#,
        );
        assert!(response
            .as_ref()
            .is_ok_and(DualConnectorDllClient::retry_load));
        for json in [
            "",
            "broken",
            r#"{"ok":true,"stage":"exchange","fields":{"39":"1"}}"#,
        ] {
            assert!(serde_json::from_str::<BridgeResponse>(json).is_err());
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn worker_refuses_unsigned_file_before_loading() -> Result<()> {
        let client = DualConnectorDllClient {
            dll_path: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"),
        };
        let payload = serde_json::to_vec(
            &client.build_bridge_request(&SmartSaleMessage::new(), Duration::from_secs(5)),
        )
        .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let resp = DualConnectorDllClient::run_ps_worker(
            Path::new(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"),
            &payload,
            Duration::from_secs(15),
            None,
        )
        .await?;
        assert!(!resp.ok && !resp.bad_image_format && resp.stage == "trust");
        Ok(())
    }

    #[test]
    fn builds_request_and_validates_approved_response() {
        let client = DualConnectorDllClient {
            dll_path: PathBuf::from(
                r"C:\Program Files (x86)\INPAS\DualConnector\DualConnector.dll",
            ),
        };
        let mut req = SmartSaleMessage::new();
        req.set_str(tags::OPERATION_CODE, ops::SALE);
        req.set_str(tags::AMOUNT, "15000");
        req.set_str(tags::CURRENCY_CODE, "643");
        req.set_str(tags::TERMINAL_ID, "95039854");

        let br = client.build_bridge_request(&req, Duration::from_secs(60));
        assert_eq!(br.fields.get("25").map(String::as_str), Some("1"));
        assert_eq!(br.fields.get("0").map(String::as_str), Some("15000"));
        assert_eq!(br.timeout_ms, 60_000);

        let mut out_fields = BTreeMap::new();
        out_fields.insert("25".to_string(), "1".to_string());
        out_fields.insert("0".to_string(), "15000".to_string());
        out_fields.insert("27".to_string(), "95039854".to_string());
        out_fields.insert("39".to_string(), "1".to_string());
        out_fields.insert("15".to_string(), "00".to_string());
        out_fields.insert("14".to_string(), "509912345678".to_string());

        let parsed = DualConnectorDllClient::parse_bridge_response(
            &req,
            BridgeResponse {
                ok: true,
                code: 0,
                stage: "exchange".to_string(),
                bad_image_format: false,
                fields: out_fields,
                ps: None,
                clr: None,
                ptr: None,
            },
            true,
        );
        assert!(parsed.is_ok(), "expected ok, got {:?}", parsed.err());
        if let Ok(msg) = parsed {
            assert_eq!(msg.get_str(tags::STATUS).as_deref(), Some("1"));
            assert_eq!(
                msg.get_str(tags::REFERENCE_NUMBER).as_deref(),
                Some("509912345678")
            );
        }
    }

    #[test]
    fn encodes_static_bridge_script_to_utf16le_base64() {
        let encoded = DualConnectorDllClient::encode_ps_command(
            &DC_BRIDGE_PS_SCRIPT
                .lines()
                .map(str::trim)
                .collect::<Vec<_>>()
                .join("\n"),
        );
        assert!(
            !encoded.is_empty() && encoded.len() < 32000,
            "{}",
            encoded.len()
        );
        assert!(DC_BRIDGE_PS_SCRIPT.contains("DualConnector.DCLink"));
        assert!(DC_BRIDGE_PS_SCRIPT.contains("FreeResources"));
    }

    fn sale_reply(
        code: i32,
        status: &str,
        host: &str,
        cr: &str,
    ) -> (SmartSaleMessage, BridgeResponse) {
        let mut req = SmartSaleMessage::new();
        req.set_str(tags::OPERATION_CODE, ops::SALE);
        req.set_str(tags::AMOUNT, "5000");
        let fields = [
            ("25", ops::SALE),
            ("0", "5000"),
            ("39", status),
            ("15", host),
            ("67", cr),
            ("10", "4276111122223333"),
            ("19", "Закрытый текст"),
        ]
        .into_iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
        (
            req,
            BridgeResponse {
                ok: code == 0,
                code,
                stage: "exchange".into(),
                bad_image_format: false,
                fields,
                ps: None,
                clr: None,
                ptr: None,
            },
        )
    }

    #[test]
    fn offline_settlement_preserves_receipt_without_command_result() -> Result<()> {
        let mut req = SmartSaleMessage::new();
        req.set_str(tags::OPERATION_CODE, ops::SETTLEMENT);
        let slip = "ВЫПОЛНЕНА УСПЕШНО В OFFLINE\nСВЕРКА ИТОГОВ ЗАКОНЧЕНА";
        let resp = BridgeResponse {
            ok: true,
            fields: BTreeMap::from([
                ("25".into(), ops::SETTLEMENT.into()),
                ("39".into(), "1".into()),
                ("15".into(), "ER3".into()),
                ("90".into(), slip.into()),
            ]),
            ..exchange_error(0)
        };
        let out = DualConnectorDllClient::parse_bridge_response(&req, resp, true)?;
        assert_eq!(out.get_str(tags::RECEIPT_DATA_90).as_deref(), Some(slip));
        Ok(())
    }

    #[test]
    fn pax_sbp_cancellation_preserves_response_text() -> Result<()> {
        let (req, mut resp) = sale_reply(0, "0", "ER3", "");
        let text = "ПРЕРВАНА ПОЛЬЗОВАТЕЛЕМ";
        resp.fields.insert("19".into(), text.into());
        let out = DualConnectorDllClient::parse_bridge_response(&req, resp, true)?;
        assert_eq!(out.get_str(tags::TEXT_RESPONSE).as_deref(), Some(text));
        Ok(())
    }

    #[test]
    fn clear_declines_and_cancellations_return_the_packet() -> Result<()> {
        for (code, status, host, cr) in [
            (0, "16", "51", ""),
            (0, "16", "Z3", "16"),
            (-1, "16", " N7 ", "16"),
            (0, "53", "", ""),
            (-12, "53", "", "53"),
            (0, "34", "", ""),
        ] {
            let (req, resp) = sale_reply(code, status, host, cr);
            let out = DualConnectorDllClient::parse_bridge_response(&req, resp, true)?;
            assert_eq!(out.get_str(tags::STATUS).as_deref(), Some(status));
        }
        Ok(())
    }

    #[test]
    fn ambiguous_replies_have_only_safe_diagnostics() {
        for (code, status, host, cr, expected) in [
            (0, "1", "51", "", "st=1, host=51, cr=-"),
            (0, "16", "00", "", "st=16, host=00, cr=-"),
            (-1, "53", "r00", "53", "st=53, host=r00, cr=53"),
            (0, "1", "00", "16", "st=1, host=00, cr=16"),
            (0, "0", "ER3", "", "st=0, host=ER3, cr=-"),
            (0, "0", "", "", "st=0, host=-, cr=-"),
            (0, "", "00", "", "st=-, host=00, cr=-"),
            (-1, "1", "00", "0", "st=1, host=00, cr=0"),
            (0, "16", "Z!", "", "st=16, host=-, cr=-"),
            (0, "4276111122223333", "Иван", "a,b", "st=-, host=-, cr=-"),
        ] {
            let (req, resp) = sale_reply(code, status, host, cr);
            let result = DualConnectorDllClient::parse_bridge_response(&req, resp, true);
            assert!(matches!(result, Err(OpenKkmError::Indeterminate(s))
                if s.ends_with(&format!("(stage=exchange, ex={code}, {expected})."))
                && !s.contains("4276111122223333") && !s.contains("Закрытый текст")));
        }
        let (req, mut resp) = sale_reply(-1, "53", "", "53");
        resp.fields.insert("0".into(), "999".into());
        assert!(
            matches!(DualConnectorDllClient::parse_bridge_response(&req, resp, true),
            Err(OpenKkmError::Indeterminate(s)) if s.contains("ex=-1, st=53"))
        );
    }

    #[test]
    fn ambiguous_exchange_failure_marks_financial_op_indeterminate() {
        let mut req = SmartSaleMessage::new();
        req.set_str(tags::OPERATION_CODE, ops::SALE);
        req.set_str(tags::AMOUNT, "5000");

        let res = DualConnectorDllClient::parse_bridge_response(
            &req,
            BridgeResponse {
                ok: false,
                code: -12,
                stage: "exchange".to_string(),
                bad_image_format: false,
                fields: BTreeMap::new(),
                ps: None,
                clr: None,
                ptr: None,
            },
            true,
        );
        assert!(
            matches!(res, Err(OpenKkmError::Indeterminate(s)) if s.contains("stage=exchange, ex=-12, st=-, host=-, cr=-"))
        );
    }

    fn exchange_error(code: i32) -> BridgeResponse {
        BridgeResponse {
            ok: false,
            code,
            stage: "exchange".to_string(),
            bad_image_format: false,
            fields: BTreeMap::new(),
            ps: None,
            clr: None,
            ptr: None,
        }
    }

    #[test]
    fn error_connect_is_decoded_with_steps_for_service_operation() {
        let mut req = SmartSaleMessage::new();
        req.set_str(tags::OPERATION_CODE, ops::TEST_LINK);
        let err = DualConnectorDllClient::parse_bridge_response(&req, exchange_error(13), false)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(
            err.starts_with(
                "Ошибка протокола (INPAS-DC-DLL): INPAS: обмен, код 13 — нет связи \
                 DualConnector с терминалом (ERROR_CONNECT). Что сделать: 1) проверьте питание"
            ),
            "{err}"
        );
        assert!(err.contains("5) перезагрузите терминал"), "{err}");
        // Ответ /Execute: расшифровка — в Error, порядок действий — в Message.
        let resp = openkkm_core::CommandResponse::from_error(
            "DeviceTest",
            "id",
            1,
            &OpenKkmError::Protocol {
                protocol: "INPAS-DC-DLL".into(),
                message: err
                    .trim_start_matches("Ошибка протокола (INPAS-DC-DLL): ")
                    .into(),
            },
        );
        assert!(
            resp.message.starts_with("Что сделать: 1) "),
            "{}",
            resp.message
        );
        assert!(!resp.indeterminate);
        // Неизвестный код — без расшифровки и без шагов, как раньше.
        let err = DualConnectorDllClient::parse_bridge_response(&req, exchange_error(-12), false)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(err.ends_with("INPAS: обмен, код -12"), "{err}");
        // Код конфигурации — шаги по DC Control.
        let err = DualConnectorDllClient::parse_bridge_response(&req, exchange_error(10), false)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(
            err.contains("(CONFIG_ERROR_DUBLCOMPORTS). Что сделать: 1) откройте DC Control"),
            "{err}"
        );
    }

    #[test]
    fn error_connect_in_payment_keeps_reconcile_text_first() -> Result<()> {
        let mut req = SmartSaleMessage::new();
        req.set_str(tags::OPERATION_CODE, ops::SALE);
        req.set_str(tags::AMOUNT, "5000");
        let err =
            DualConnectorDllClient::parse_bridge_response(&req, exchange_error(13), true).err();
        let Some(OpenKkmError::Indeterminate(text)) = err else {
            return Err(OpenKkmError::Internal(format!(
                "ожидался Indeterminate: {err:?}"
            )));
        };
        assert!(
            text.starts_with(
                "INPAS: результат операции 1 неизвестен. Не повторяйте операцию до сверки с \
                 терминалом (stage=exchange, ex=13, st=-, host=-, cr=-). Причина: нет связи \
                 DualConnector с терминалом (ERROR_CONNECT). Что сделать: 1) "
            ),
            "{text}"
        );
        let resp = openkkm_core::CommandResponse::from_error(
            "PayByPaymentCard",
            "id",
            1,
            &OpenKkmError::Indeterminate(text),
        );
        assert!(resp.indeterminate && resp.requires_reconciliation);
        assert_eq!(resp.status, openkkm_core::ExecuteStatus::Run);
        assert!(
            resp.message
                .starts_with(openkkm_core::api::INDETERMINATE_HINT),
            "{}",
            resp.message
        );
        assert!(
            resp.message.contains(". Что сделать: 1) "),
            "{}",
            resp.message
        );
        assert!(
            resp.message.ends_with("; затем выполните сверку итогов"),
            "{}",
            resp.message
        );
        Ok(())
    }

    #[test]
    fn bridge_trace_keeps_runtime_versions_and_bitness() -> Result<()> {
        let resp: BridgeResponse = serde_json::from_str(
            r#"{"ok":false,"code":13,"stage":"exchange","bad_image_format":false,"fields":{},"ps":[5,1,26100,1],"clr":[4,0,30319,42000],"ptr":4}"#,
        )
        .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let trace = trace_from_response(
            &resp,
            Path::new(r"C:\Windows\SysWOW64\WindowsPowerShell\v1.0\powershell.exe"),
            false,
        );
        assert_eq!(trace.stage, "exchange");
        assert_eq!(trace.code, 13);
        assert_eq!(trace.powershell_x86, Some(true));
        assert_eq!(trace.ptr_size, Some(4));
        assert_eq!(trace.clr_version, Some(vec![4, 0, 30319, 42000]));
        assert_eq!(trace.ps_version, Some(vec![5, 1, 26100, 1]));
        // Неопределённые части версии (-1) отбрасываются, строки и мусор не принимаются.
        assert_eq!(
            version_numbers(&serde_json::json!([5, 1, -1, -1])),
            Some(vec![5, 1])
        );
        for bad in [
            serde_json::json!("5.1.26100.1"),
            serde_json::json!([5, -2, 1]),
            serde_json::json!([1, 2, 3, 4, 5]),
            serde_json::json!([1, "x"]),
            serde_json::json!([[1]]),
            serde_json::json!([]),
        ] {
            assert_eq!(version_numbers(&bad), None, "{bad}");
        }
        // Старый мост (без версий) по-прежнему разбирается.
        let old: BridgeResponse = serde_json::from_str(r#"{"ok":false,"code":-1,"stage":"trust"}"#)
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        assert_eq!(old.ps, None);
        record_bridge_trace(trace);
        // Другие тесты моста могут записать свои сведения параллельно.
        assert!(last_bridge_trace().is_some());
        assert!(DC_BRIDGE_PS_SCRIPT.contains("[IntPtr]::Size"));
        Ok(())
    }
}
