## What’s new in 2.2.4

A small update that repairs the settings menu and adds the device work contributed since 2.2.3.

### Fixed

- **Settings menu.** Long labels were cut off, the check marks (✓) could not be seen in some languages, and **Exit** was missing at the bottom. The menu now sizes itself to its text in all 22 languages.
- **Display and language lists.** A disconnected display’s name no longer runs under the Left / Right / Off buttons, and the language list stays on the screen at larger display scales.
- **“Add wireless device”** (@smasimar, #50). A device that answers slowly no longer freezes the 20-second countdown.

### New devices

| Device | Connection | Notes |
|---|---|---|
| **Attack Shark G3 Pro** | 2.4 GHz receiver (`1D57:FA60`), USB cable (`1D57:212C`) | Tested on hardware by @serge-create (#52). On the cable it shows the charging state without a percentage. |
| **Audeze Maxwell / Maxwell 2** | charging state | By @smasimar (#51). Certain on a USB data cable; on a wall charger it is estimated for the Maxwell 2 and can lag 1–2 minutes. The original Maxwell and the Xbox versions are not tested yet. |
| **GameSir G7 Pro 8K** | receiver `3537:10FE` | Not tested on hardware yet (#49). If the receiver does not answer, the Xbox battery level is shown as before. |

**Updating:** choose **Check for updates** in the app, or run the new Setup. Your settings are kept.

Thanks to @smasimar, @serge-create, @harlayzhou and everyone who sent a report.

## Verification

- Microsoft Defender: custom file scan (ScanType 3) after SignatureUpdate — **no threats found** in the final Setup, app or portable ZIP.
- **Wireless Battery - Setup:** [VirusTotal report](https://www.virustotal.com/gui/file/ec77f76b1b5a65f778eda5302d47c6733190191f3f05fdedcd6c0f262cb86807) — 2/70 on 2026-12-26, Microsoft clean
- **Wireless Battery - Portable:** [VirusTotal report](https://www.virustotal.com/gui/file/68fc6e6b51941270f5f72166abb00e335a1242895f45c1c9e41c96b55104e080) — 2/70 on 2026-12-26, Microsoft clean
- **SHA-256 (from `SHA256.txt`):**
  - Setup `WirelessBattery-Setup.exe`: `ec77f76b1b5a65f778eda5302d47c6733190191f3f05fdedcd6c0f262cb86807`
  - Portable `WirelessBattery.exe`: `68fc6e6b51941270f5f72166abb00e335a1242895f45c1c9e41c96b55104e080`

The installer is not code-signed, so SmartScreen may show an unknown-publisher warning.
