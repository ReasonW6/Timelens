---
status: accepted
---

# Separate the elevated collector from the UI

Timelens will request administrator consent during installation and register a narrow collector to start at user logon with the required elevated rights, while its tray UI, timeline, reports, and AI client run without elevation. This preserves the requested no-recurring-UAC experience and access to elevated application windows without giving the much larger interactive and network-facing surface administrator authority.

## Consequences as implemented

The decision above still holds; these notes record where the implementation differs from what was first written down.

- AI summaries were removed ([ticket 18](../wayfinder/timelens-v1/issues/18-remove-ai-summaries.md)), so there is no AI client, and the unelevated side is no longer network-facing: the application makes no network requests.
- Stored usage reports were removed too ([ticket 19](../wayfinder/timelens-v1/issues/19-remove-stored-usage-reports.md)); the statistics page computes its figures on demand.
