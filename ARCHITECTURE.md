# OpenKKM — Architecture & Reliability Engineering

## 1. Design Philosophy

OpenKKM is a clean-room, high-stability **Fiscal & Acquiring Bridge** written in **Rust** for retail POS environments on Windows and Linux. It eliminates the classic failure modes of legacy retail middleware:

| Failure Mode | OpenKKM Engineering Solution |
|---|---|
| Concurrent port corruption / deadlocks | **Per-Device Tokio Actor**: each physical device owns a single bounded `mpsc` command queue and exclusive I/O ownership — zero shared mutexes across hardware ports. |
| Double fiscalization on client retries | **Crash-Safe WAL Idempotency Store**: every `IdCommand` is persisted to an append-only JSONL write-ahead log (`commands_wal.jsonl`); duplicate submissions return the cached result (`Status = 5` / `AlreadyDone`) even after server restarts. |
| USB/COM port renumbering & DHCP IP drift | **Plug-and-Play Auto-Discovery & Self-Healing Watcher**: scans USB/COM ports (ATOL VID `0x2912`, PAX VID `0x2FB8`, Verifone, Ingenico, FTDI/CP210x/CH340) and LAN ARP tables (PAX OUI `C8:40:52`), tracks devices by stable hardware ID (`serialNumber` / `TerminalID` / MAC), and automatically rebinds slots in place when Windows changes `COM3 -> COM7` or DHCP changes a terminal's IP. |
| Serial / TCP hangs & leaked handles | **Resilient Async Transport**: strict per-operation `tokio::time::timeout`, explicit RX buffer purge before every frame, exponential backoff reconnect, and RAII handle release on error. |
| Unhandled exceptions & panics | **`#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]`** enforced across all runtime crates. |
| Heavy GPU/GUI crashes killing fiscal I/O | **Headless Daemon / Windows Service** + zero-dependency embedded **Web UI** + standalone Native Messaging host (`openkkm-addin`). |

## 2. Supported Hardware & Protocols

- **ATOL Platform 5.0 (АТОЛ 11Ф, 22Ф, 25Ф, 30Ф, 50Ф, 55Ф, 77Ф, 91Ф, Sigma)**:
  - **Dynamic ATOL Driver v10 (`fptr10.dll` / `libfptr10.so`)** loaded dynamically at runtime when installed on the host OS, isolated inside a timeout-guarded blocking worker with automatic handle close/reopen on failure and **USB Auto-Connect (`TransportConfig::UsbAuto`)**.
  - **Pure-Rust Atol Protocol v5** binary framing (`0xFE` STX, `0xFD` byte-stuffing, CRC-8 Dallas/Maxim `0x31`, Task Buffer `ADD 0xC1` / `ACK 0xC2` / `REQ 0xC3` / `ABORT 0xC4`) for direct transports and fault-injection testing.
  - Full **FFD 1.05 / 1.2** support, binary TLV codec (CP866, VLN, FVLN, nested STLV), GS1 DataMatrix marking validation, **Честный ЗНАК Permit Mode** (CDN v4 API + Local Module ТС ПИоТ).
- **INPAS SmartSale / DualConnector SA (PAX S300, PAX Q25, Verifone, Ingenico)**:
  - Pure-Rust binary wire protocol over TCP and COM/USB-Serial: `STX (0x02)` + 2-byte LE length + 3-byte TLV tags (`[tag: u8, len_lo, len_hi, value...]`) + CRC-16 (`0x8005`), `ACK`/`NAK` retry loop, automatic slip retrieval (`Op 63 Mode2=16`), CP1251 receipt decoding.
  - Full acquiring command set: sale, return, cancel/void, pre-auth, auth confirmation, cancel auth, emergency reversal, settlement, terminal reports, transaction details.
- **Built-in Stateful Emulators**:
  - `KktEmulator` (FFD 1.2 shift lifecycle, receipts, QR generation, counters, cash balance, archive lookup) and `GateEmulator` (acquiring terminal with slips and reversal).

## 3. Workspace Structure

```text
crates/
├── openkkm-core             # HTTP JSON API schema, FFD 1.2 TLV codec, GS1 marking + Permit Mode, WAL store, config, traits
├── openkkm-transport        # Async Serial + TCP transport with strict timeouts, RX purge, auto-reconnect, MockTransport
├── openkkm-driver-atol      # ATOL 5.x driver: dynamic isolated fptr10 backend + pure-Rust Protocol v5 framing
├── openkkm-driver-inpas     # Pure-Rust INPAS SmartSale (SA) driver over TCP and COM
├── openkkm-driver-emulator  # Stateful FFD 1.2 KKT and acquiring terminal emulators
├── openkkm-discovery        # Plug-and-Play USB/COM + LAN ARP discovery and active protocol probers
├── openkkm-server           # Axum HTTP/HTTPS server, per-device actor manager, hot-plug watcher, Web UI, Windows Service
└── openkkm-addin            # Standalone Chrome/Firefox Native Messaging stdio-to-HTTP bridge
```
