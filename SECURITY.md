# Security

OwnDesk lets other devices see and control your computers and phones, so
security problems matter more than most bugs.

## Reporting a problem

Please **don't open a public issue** for a security problem. Use GitHub's
private reporting instead: the **Security** tab of this repository, then
**Report a vulnerability**. Only the maintainer sees the report.

Include what you can of:

- what an attacker could do, and from where (same network, Tailscale,
  through a rendezvous server, a paired device, a stranger);
- the steps or a proof of concept;
- the OwnDesk version (`owndesk status` on a PC, or the version on the app's
  machine list) and the Windows, Android or Linux version.

You should hear back within a week. Fixes ship as a new release, which the
apps install by themselves unless updates were turned off.

## What's in scope

The Windows host and service, the apps (Windows, Android, Linux), the phone
and Linux hosts, the browser viewer page, the rendezvous Worker, the update
signing, and the release workflow.

[docs/security.md](docs/security.md) says what OwnDesk is
designed to protect and what it doesn't (for example, a browser can't check
the PC's certificate the way the app does). Reports of those known limits are
still welcome if you find a way to make them worse than described.

## Supported versions

Only the latest release gets fixes.
