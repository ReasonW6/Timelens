---
status: accepted
---

# Authenticate the pipe peer, and state what that proves

The core and the elevated collector run as the same Windows user and Timelens has no code-signing certificate, so neither side can hold a secret or check a signature that another program of that user could not reach. Each side therefore authenticates the *process* at the other end of the named pipe by facts that Windows reports about it, and this record says how far those facts carry.

## What is checked

Both sides ask Windows for the process id behind the pipe, open that process once, and put every question to that one handle, before reading anything the peer sent:

- It runs in the same session and as the same user.
- Its executable has the fixed name and lies in the one directory it may come from: the directory named by the administrator-owned task definition, or this executable's own directory when no task names one. The location is the one Windows reports for the running image. It is compared as it is, with 8.3 names written out; resolving the path again would follow a link that was put there since.
- The core also requires an elevated collector when the collector task runs with the highest privileges *and* the core's own token is the limited half of an administrator's token pair.

The peer must then name its own process and session correctly and return a fresh nonce. The handshake, and each message after it, have a deadline, so a peer that connects and stays silent is dropped.

The elevation requirement follows the token and not the task alone, because "highest privileges" means whatever the user has. For a standard user, whom an administrator installed Timelens for, the same task runs the collector unelevated; that is a complete installation and its collector is accepted. An isolated run without a task (`--data-dir`) asks for no elevation either. When the core cannot read the task, it asks for elevation wherever the user has an elevated token. A collector that an administrator starts by hand, unelevated, exits before it takes the single-instance mutex, so that the core can start the real one through its task.

## What this proves, and what it does not

- For an administrator with UAC, the events the core stores come from a process that was started from the protected directory *and* elevated. An ordinary program of the same user can start the real collector unelevated and tamper with it, but the core no longer accepts it. This says who delivers the events, not where each one was made: the collector's offline buffer and its key lie in the user's own directory, so what waits there is not covered.
- For a standard user, the check only proves that the image came from the protected directory. Any program of that user can tamper with an unelevated collector.
- The collector cannot tell a tampered core from an intact one: the core runs with ordinary privileges, where every program of the user can reach it, and its installation directory may lie below folders the user controls. The protocol is what limits this. The collector takes nothing from the core but acknowledgements and whether to send live input; no path, command or setting comes over the pipe.
- Programs that are elevated or run as an administrator or SYSTEM are out of scope, and so is refusing service: a program of the same user can take the pipe name first, connect repeatedly or end the core. The collector then keeps its data in the spool, and the loss shows as a monitoring gap.

## The installer's part

The protected directory and the task definitions carry all of this, so the elevated scripts must not be led astray by what the user controls:

- They only load modules that come with Windows, whatever the user's environment says.
- They change permissions through open handles, never by a path that could have become a link in the meantime, and only on the installation directories. A data directory anywhere else is created by the core with the user's own rights.

Elevation keeps the user's environment, and parts of it take effect before the first line of a script runs. Prompting through UAC separates an administrator's two tokens but is not a security boundary in Windows, and Timelens does not claim to make it one.

## Considered Options

Comparing the volume serial number and file id of the peer's image was rejected: the image would have to be opened by its path, which follows the very links the comparison should rule out. Requiring elevation always was rejected because it would lock out installations for standard users. An encrypted or keyed channel was rejected because the core's key would be readable by every program of the user.
