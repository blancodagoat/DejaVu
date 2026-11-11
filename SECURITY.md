# Security Policy

## Supported versions

Only the [latest release](https://gitlab.com/blancodadev/DejaVu/-/releases/permalink/latest) is
supported. Update to it before reporting.

DejaVu does not update itself. The optional update check (Settings, off by default) makes one GET
to the GitLab releases API and tells you when a newer version exists. To update, run the newer
installer; it replaces the installed version and keeps your settings.

## Reporting a vulnerability

Please **do not open a public issue** for security problems.

Report privately by email to **blancoleodagoat@gmail.com**.

You can expect an acknowledgement within a few days. DejaVu runs locally: no uploads and no
telemetry, and the only network traffic is that update check, when you turn it on. The surface
that matters is:

- file handling, and the recorded video on disk;
- Win32 and COM interop;
- MP4 box reading;
- WIC image decoding;
- the update check's network GET (over WinHTTP);
- the installer.
