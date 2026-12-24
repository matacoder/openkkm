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
use openkkm_core::{OpenKkmError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Locate an already-installed `DualConnector.dll` on Windows.
pub fn find_installed_dualconnector_dll() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let candidates = [
            r"C:\Program Files (x86)\INPAS\DualConnector\DualConnector.dll",
            r"C:\Program Files\INPAS\DualConnector\DualConnector.dll",
            r"C:\INPAS\DualConnector\DualConnector.dll",
            r"C:\DualConnector\DualConnector.dll",
        ];
        for path in candidates {
            let p = PathBuf::from(path);
            if p.is_file() {
                return Some(p);
            }
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let adjacent = dir.join("DualConnector.dll");
                if adjacent.is_file() {
                    return Some(adjacent);
                }
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[derive(Debug, Serialize)]
struct BridgeRequest {
    dll_path: String,
    timeout_ms: u32,
    fields: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct BridgeResponse {
    ok: bool,
    #[serde(default)]
    code: i32,
    #[serde(default)]
    stage: String,
    #[serde(default)]
    error: String,
    #[serde(default)]
    bad_image_format: bool,
    #[serde(default)]
    fields: BTreeMap<String, String>,
}

/// Static PowerShell + embedded C# bridge script.
/// Receives `BridgeRequest` JSON on UTF-8 `stdin` and writes `BridgeResponse` JSON on UTF-8 `stdout`.
/// Never interpolates untrusted values into script source!
#[cfg(any(windows, test))]
const DC_BRIDGE_PS_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
[Console]::InputEncoding = New-Object System.Text.UTF8Encoding($false)
[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false)

$raw = [Console]::In.ReadToEnd()
if ([string]::IsNullOrWhiteSpace($raw)) {
    [Console]::Out.Write('{"ok":false,"stage":"input","error":"Пустой запрос к DualConnector.dll"}')
    exit 0
}

$req = $raw | ConvertFrom-Json
$dllPath = [string]$req.dll_path
if (-not (Test-Path -LiteralPath $dllPath)) {
    $resp = @{ ok = $false; stage = 'load'; error = "Файл не найден: $dllPath" } | ConvertTo-Json -Compress
    [Console]::Out.Write($resp)
    exit 0
}

$dllDir = Split-Path -Parent $dllPath
Set-Location -LiteralPath $dllDir

$cs = @'
using System;
using System.Collections.Generic;
using System.IO;
using System.Reflection;

public static class OpenKkmDcBridge {
    private static string _baseDir;

    public static Dictionary<string, object> Execute(string dllPath, int timeoutMs, Dictionary<string, string> inFields) {
        var result = new Dictionary<string, object>();
        var outFields = new Dictionary<string, string>();
        result["ok"] = false;
        result["code"] = -1;
        result["stage"] = "load";
        result["error"] = "";
        result["bad_image_format"] = false;
        result["fields"] = outFields;

        _baseDir = Path.GetDirectoryName(dllPath);
        ResolveEventHandler resolver = delegate(object sender, ResolveEventArgs args) {
            try {
                string name = new AssemblyName(args.Name).Name + ".dll";
                string candidate = Path.Combine(_baseDir, name);
                if (File.Exists(candidate)) return Assembly.LoadFrom(candidate);
            } catch {}
            return null;
        };
        AppDomain.CurrentDomain.AssemblyResolve += resolver;
        try {
            Assembly asm;
            try {
                asm = Assembly.LoadFrom(dllPath);
            } catch (BadImageFormatException bife) {
                result["bad_image_format"] = true;
                result["error"] = bife.Message;
                return result;
            }

            Type linkType = asm.GetType("DualConnector.DCLink", false);
            Type packetType = asm.GetType("DualConnector.SAPacket", false);
            Type ipacketType = asm.GetType("DualConnector.ISAPacket", false) ?? packetType;
            if (linkType == null || packetType == null) {
                result["error"] = "В DualConnector.dll не найдены классы DualConnector.DCLink / DualConnector.SAPacket";
                return result;
            }

            object dclink = Activator.CreateInstance(linkType);
            object query = Activator.CreateInstance(packetType);
            object response = Activator.CreateInstance(packetType);

            result["stage"] = "init";
            MethodInfo initMethod = linkType.GetMethod("InitResources");
            int initCode = 0;
            if (initMethod != null) {
                object r = initMethod.Invoke(dclink, null);
                if (r is int) initCode = (int)r;
            }
            if (initCode != 0) {
                result["code"] = initCode;
                result["error"] = ReadErrDesc(linkType, dclink, "InitResources вернул код " + initCode);
                return result;
            }

            try {
                ApplyInputFields(packetType, query, inFields);

                result["stage"] = "exchange";
                MethodInfo exMethod = FindExchangeMethod(linkType);
                if (exMethod == null) {
                    result["error"] = "В DualConnector.DCLink не найден метод Exchange";
                    return result;
                }

                ParameterInfo[] ps = exMethod.GetParameters();
                object[] invokeArgs;
                if (ps.Length == 3) {
                    invokeArgs = new object[] { query, response, timeoutMs };
                } else if (ps.Length == 2) {
                    invokeArgs = new object[] { query, response };
                } else {
                    result["error"] = "Неподдерживаемая сигнатура DCLink.Exchange (" + ps.Length + " параметров)";
                    return result;
                }

                object exRes = exMethod.Invoke(dclink, invokeArgs);
                int exCode = (exRes is int) ? (int)exRes : 0;
                object outPacket = invokeArgs[1] ?? response;

                ExtractOutputFields(ipacketType, outPacket, outFields);
                result["code"] = exCode;
                if (exCode != 0) {
                    result["error"] = ReadErrDesc(linkType, dclink, "Exchange вернул код " + exCode);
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
        } catch (TargetInvocationException tie) {
            Exception inner = tie.InnerException ?? tie;
            if (inner is BadImageFormatException) result["bad_image_format"] = true;
            result["error"] = inner.Message;
            return result;
        } catch (Exception ex) {
            if (ex is BadImageFormatException) result["bad_image_format"] = true;
            result["error"] = ex.Message;
            return result;
        } finally {
            AppDomain.CurrentDomain.AssemblyResolve -= resolver;
        }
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

    private static string ReadErrDesc(Type t, object obj, string fallback) {
        try {
            PropertyInfo p = t.GetProperty("ErrorDescription");
            if (p != null) {
                object v = p.GetValue(obj, null);
                if (v != null) {
                    string s = v.ToString().Trim();
                    if (!string.IsNullOrEmpty(s)) return s;
                }
            }
        } catch {}
        return fallback;
    }

    private static void SetProp(Type t, object obj, string propName, string val) {
        if (string.IsNullOrEmpty(val)) return;
        PropertyInfo p = t.GetProperty(propName);
        if (p == null || !p.CanWrite) return;
        Type pt = p.PropertyType;
        if (pt == typeof(string)) {
            p.SetValue(obj, val, null);
        } else if (pt == typeof(int)) {
            int n;
            if (int.TryParse(val, out n)) p.SetValue(obj, n, null);
        } else if (pt == typeof(long)) {
            long n;
            if (long.TryParse(val, out n)) p.SetValue(obj, n, null);
        }
    }

    private static void ApplyInputFields(Type t, object q, Dictionary<string, string> f) {
        var map = new Dictionary<string, string> {
            {"0", "Amount"},
            {"1", "AdditionalAmount"},
            {"4", "CurrencyCode"},
            {"13", "AuthorizationCode"},
            {"14", "ReferenceNumber"},
            {"25", "OperationCode"},
            {"26", "TerminalTrxID"},
            {"27", "TerminalID"},
            {"64", "CommandMode"},
            {"65", "CommandMode2"},
            {"86", "AdditionalData"}
        };
        foreach (var kv in map) {
            string val;
            if (f.TryGetValue(kv.Key, out val)) {
                SetProp(t, q, kv.Value, val);
            }
        }
    }

    private static void ReadProp(Type t, object obj, string propName, string tagKey, Dictionary<string, string> dst) {
        try {
            PropertyInfo p = t.GetProperty(propName);
            if (p == null || !p.CanRead) return;
            object v = p.GetValue(obj, null);
            if (v == null) return;
            if (v is int) {
                int n = (int)v;
                if (n == -1) return;
                dst[tagKey] = n.ToString();
            } else {
                string s = v.ToString();
                if (!string.IsNullOrEmpty(s)) dst[tagKey] = s;
            }
        } catch {}
    }

    private static void ExtractOutputFields(Type t, object resp, Dictionary<string, string> dst) {
        if (resp == null) return;
        Type actual = resp.GetType();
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
    [Console]::Out.Write(($res | ConvertTo-Json -Depth 4 -Compress))
} catch {
    $errResp = @{ ok = $false; stage = 'bridge'; error = $_.Exception.Message } | ConvertTo-Json -Compress
    [Console]::Out.Write($errResp)
}
"#;

/// Client invoking the official installed `INPAS DualConnector.dll` on Windows.
pub struct DualConnectorDllClient {
    dll_path: PathBuf,
}

impl DualConnectorDllClient {
    pub fn new(dll_path: Option<String>) -> Result<Self> {
        let resolved = match dll_path.filter(|s| !s.trim().is_empty()) {
            Some(p) => PathBuf::from(p.trim()),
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

    /// Lightweight check that the configured `DualConnector.dll` exists on disk.
    pub async fn probe_installed(&self) -> Result<()> {
        if self.dll_path.is_file() {
            Ok(())
        } else {
            Err(OpenKkmError::DeviceNotFound(format!(
                "Библиотека INPAS DualConnector.dll не найдена по пути {}",
                self.dll_path.display()
            )))
        }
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
        if !resp.ok {
            let err_msg = if resp.error.trim().is_empty() {
                format!(
                    "Ошибка INPAS DualConnector.dll (этап {}, код {})",
                    resp.stage, resp.code
                )
            } else {
                format!(
                    "INPAS DualConnector.dll ({}, код {}): {}",
                    resp.stage,
                    resp.code,
                    resp.error.trim()
                )
            };
            if is_financial && resp.stage == "exchange" && resp.code != 0 {
                // If exchange failed ambiguously without a terminal decline status, flag indeterminate
                let has_status = resp
                    .fields
                    .get("39")
                    .is_some_and(|s| !s.trim().is_empty() && s.trim() != "0");
                if !has_status {
                    return Err(OpenKkmError::Indeterminate(format!(
                        "{err_msg}. Проверьте итог на терминале перед повтором."
                    )));
                }
            }
            return Err(OpenKkmError::Protocol {
                protocol: "INPAS-DC-DLL".to_string(),
                message: err_msg,
            });
        }

        let mut out = SmartSaleMessage::new();
        for (k, v) in resp.fields {
            if let Ok(tag) = k.parse::<u8>() {
                out.set_str(tag, &v);
            }
        }
        if out.fields.is_empty() {
            return Err(OpenKkmError::Protocol {
                protocol: "INPAS-DC-DLL".to_string(),
                message: "DualConnector.dll вернул пустой ответ ISAPacket".to_string(),
            });
        }
        validate_reply(req, &out)?;
        Ok(out)
    }

    #[cfg(windows)]
    async fn run_ps_worker(
        ps_exe: &Path,
        work_dir: &Path,
        payload_json: &[u8],
        hard_timeout: Duration,
    ) -> Result<BridgeResponse> {
        use tokio::io::AsyncWriteExt;
        use tokio::process::Command;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let encoded = Self::encode_ps_command(DC_BRIDGE_PS_SCRIPT);
        let mut cmd = Command::new(ps_exe);
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
            &encoded,
        ])
        .current_dir(work_dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd.spawn().map_err(|e| OpenKkmError::Transport {
            endpoint: ps_exe.display().to_string(),
            message: format!("Не удалось запустить мост DualConnector.dll: {e}"),
        })?;

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(payload_json).await;
            let _ = stdin.shutdown().await;
        }

        let output = tokio::time::timeout(hard_timeout, child.wait_with_output())
            .await
            .map_err(|_| OpenKkmError::Timeout {
                timeout_ms: hard_timeout.as_millis() as u64,
                context: "Тайм-аут вызова INPAS DualConnector.dll".to_string(),
            })?
            .map_err(|e| OpenKkmError::Transport {
                endpoint: ps_exe.display().to_string(),
                message: format!("Ошибка ожидания моста DualConnector.dll: {e}"),
            })?;

        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if stdout.is_empty() {
            return Err(OpenKkmError::Protocol {
                protocol: "INPAS-DC-DLL".to_string(),
                message: if stderr.is_empty() {
                    format!(
                        "Мост DualConnector.dll завершился без ответа (код {:?})",
                        output.status.code()
                    )
                } else {
                    format!("Ошибка моста DualConnector.dll: {stderr}")
                },
            });
        }

        serde_json::from_str::<BridgeResponse>(&stdout).map_err(|e| OpenKkmError::Protocol {
            protocol: "INPAS-DC-DLL".to_string(),
            message: format!(
                "Некорректный JSON-ответ моста DualConnector.dll ({e}): {}",
                stdout.chars().take(180).collect::<String>()
            ),
        })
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
        if list.is_empty() {
            list.push(PathBuf::from("powershell.exe"));
        }
        list
    }

    pub async fn exchange(
        &self,
        msg: &SmartSaleMessage,
        timeout: Duration,
    ) -> Result<SmartSaleMessage> {
        self.probe_installed().await?;
        let req_op = msg.get_str(tags::OPERATION_CODE).unwrap_or_default();
        let is_financial = matches!(
            req_op.as_str(),
            ops::SALE | ops::RETURN | ops::CANCEL | ops::PRE_AUTH | ops::EMERGENCY_REVERSAL
        );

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
            let payload_json =
                serde_json::to_vec(&bridge_req).map_err(|e| OpenKkmError::Internal(e.to_string()))?;
            let work_dir = self
                .dll_path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            let hard_timeout = timeout + Duration::from_secs(12);

            let candidates = self.select_powershell_candidates();
            let mut last_resp: Option<BridgeResponse> = None;
            for (idx, ps_exe) in candidates.iter().enumerate() {
                let resp = Self::run_ps_worker(ps_exe, &work_dir, &payload_json, hard_timeout)
                    .await
                    .map_err(|e| {
                        if is_financial && matches!(e, OpenKkmError::Timeout { .. }) {
                            OpenKkmError::Indeterminate(format!(
                                "INPAS DualConnector.dll: истекло время ожидания ответа ({e}). Проверьте итог операции на терминале перед повтором."
                            ))
                        } else {
                            e
                        }
                    })?;
                if resp.bad_image_format && idx + 1 < candidates.len() {
                    tracing::info!(
                        ps = %ps_exe.display(),
                        "DualConnector.dll bitness mismatch; retrying with alternate PowerShell architecture"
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
mod tests {
    use super::*;

    #[test]
    fn builds_request_and_validates_approved_response() {
        let client = DualConnectorDllClient {
            dll_path: PathBuf::from(r"C:\Program Files (x86)\INPAS\DualConnector\DualConnector.dll"),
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
                error: String::new(),
                bad_image_format: false,
                fields: out_fields,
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
        let encoded = DualConnectorDllClient::encode_ps_command(DC_BRIDGE_PS_SCRIPT);
        assert!(!encoded.is_empty());
        assert!(DC_BRIDGE_PS_SCRIPT.contains("DualConnector.DCLink"));
        assert!(DC_BRIDGE_PS_SCRIPT.contains("FreeResources"));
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
                error: "Timeout waiting for host".to_string(),
                bad_image_format: false,
                fields: BTreeMap::new(),
            },
            true,
        );
        assert!(matches!(res, Err(OpenKkmError::Indeterminate(_))));
    }
}
