# P214 — Cross-platform service and desktop support for envd

**Status** — Proposed, 2026-12-01.

An agent targets one Lightspeed environment to build an application and test
its GUI. A daemon starts at boot, owns that environment's connection, and can
run the build before anyone signs in. When the test account signs in, a
second invocation of the same executable joins the daemon as a desktop
worker. The agent can then request the desktop to run its GUI test. Signing
out withdraws desktop access while the daemon continues serving builds.

## Starting point

The Windows test VM demonstrates the desktop half of this design. A sign-in
task launches the **whole daemon** as the non-admin test account. Transferring
that account's interactive session to the VM console let a tool capture the
desktop through the gateway after the RDP client closed. This arrangement
ties registration and headless work to the test account's login. The design
below moves those responsibilities into a boot service.

Running `lightspeed-envd` directly is also a supported deployment. The
current entry point reads arguments and environment variables and runs in
the foreground. Docker, Kubernetes and the Incus systemd unit already
supervise it this way. Preserve that invocation, its configuration, signals
and exit codes. A headless container needs only its existing entrypoint and
one process. Both passive listening and outbound registration remain daemon
transport choices. [Daemon entry point](../../crates/environment-daemon/src/main.rs)
· [Incus unit](../../crates/environment-provider-incus/image/lightspeed-envd.service)
· [Registered deployments](../documentation/environments/registered-daemons.md)

## One executable, two process roles

| Responsibility | Machine daemon | Desktop worker |
| --- | --- | --- |
| Lifetime | Runs in the foreground or under the native service manager from boot. | Runs under the configured test account for the lifetime of its graphical session. |
| Identity and transport | Owns the daemon key, registration, data connections and environment ID. | Authenticates to a local daemon endpoint and identifies its OS session. |
| Execution | Handles filesystem operations, transfers and ordinary process, job and managed-server launches. | Launches desktop-requested children in the test user's session and supervises their process trees. |
| State | Owns public handles, job records, server journals, output retention and environment idle accounting. | Streams output and lifecycle events to the daemon and applies input, cancellation and termination to children it owns. |

Screen capture, input and application automation belong to the test tools.
Envd's responsibility is to launch those tools with the right OS identity,
session and working directory. Both accounts need the intended access to the
same environment workspace. Keep the daemon's private state outside that
workspace and accessible only to the daemon account and the administrator.

## Installation and startup

Publish one executable per supported OS/architecture target. Service
installation is explicit. Installing desktop support additionally names the
test account and installs its session launcher. The operator can install
just the machine service on a headless host.

| Host | Boot service | Desktop startup |
| --- | --- | --- |
| Windows | Register the executable with Service Control Manager using an explicit service invocation. Implement the native service entry point, report start/stop status and route stop controls into the daemon's shutdown path. | Install a Task Scheduler sign-in task for the chosen account using its interactive token. Launch the same executable in desktop-worker mode. |
| Linux | Install a systemd system unit that runs the foreground daemon as a dedicated service user. | Install a systemd user unit started with the graphical session and stopped with `PartOf=graphical-session.target` on desktops that integrate with that target. |
| macOS | Install a launchd LaunchDaemon with a dedicated service account and a machine-owned state path. | Install a LaunchAgent in the chosen account's GUI session. Provision the permissions required by the actual capture and input tools. |

Service setup specifies absolute executable, workspace and state paths and
gives the service account only the permissions its jobs need. The supervisor
restarts after recoverable failures and honors envd's terminal registration
outcomes. The desktop worker can start on either side of a daemon restart
and retry its local connection. For unattended GUI testing after a reboot,
the host operator must arrange a usable graphical login for the test account.
[Windows interactive task logon](https://learn.microsoft.com/en-us/windows/win32/api/taskschd/ne-taskschd-task_logon_type)
· [systemd graphical sessions](https://www.freedesktop.org/software/systemd/man/latest/systemd.special.html#graphical-session.target)
· [Apple daemons and agents](https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPSystemStartup/Chapters/DesigningDaemons.html)

## Desktop requests and readiness

Use an explicit desktop requirement on the operation that launches the tool.
For example, the build of a desktop application uses an ordinary `job/start`.
Its GUI smoke test submits a job to the same environment with
`"desktop": "required"` on that job's spec (proposed spelling). An omitted
requirement uses the daemon's existing execution context. This also preserves
the behavior of foreground daemons deliberately run in an interactive shell.

Carry the same choice through `process/start` for interactive processes and
`server/start` for managed agents or tool servers. Advertise the launch
families that implement desktop placement. Include placement in the
idempotency comparison and keyed server reuse rules so a desktop request
can only attach to an instance launched for that context. Reads, writes,
cancellation and stop continue to use the original handle. Existing
environment authorization applies to every launch.

Report machine and desktop readiness separately in the environment API and
its clients. Machine readiness follows the existing environment lifecycle
and daemon route. Desktop capability describes configured support. Desktop
readiness describes whether the selected account has a usable session now.

| Observation | Result when starting desktop work |
| --- | --- |
| No current daemon observation, including after disconnect | Desktop state is unknown. Re-establish the environment route and obtain fresh status. |
| Daemon reachable, desktop support disabled for this launch family | Return `capabilityUnavailable` for desktop placement. |
| Support enabled, worker absent or session unusable | Return `failedPrecondition` with a proposed `desktopUnavailable` reason. Headless launches remain available. |
| Worker authenticated and its session usable | Recheck the session at dispatch and launch under the test account. |

The daemon takes an initial session report, accepts changes and expires
readiness on worker loss. A live IPC connection alone cannot establish
readiness. Use the platform's session, lock and display signals. Expose a
reason when a session becomes unusable. Individual tools report failures
specific to their permissions or automation backend.

Expose a current status read on the data plane so passive daemons can answer
too. Registered daemons also send a full status on registration and changes
on their control connection. Scope observations to the current connection
owner and daemon instance so an old connection cannot restore stale readiness.
The daemon makes the final placement decision even if a client just observed
a ready desktop.

## Local dispatch and loss of a session

Use a local-only named pipe on Windows and a Unix-domain socket on Linux and
macOS. Protect the endpoint with OS permissions. Authenticate both peers
and bind the worker to the configured OS account and verified session. The
worker receives scoped launch instructions and access to its own children.
Gateway credentials and the daemon's private state stay with the daemon.
For the first release, configure one test account and select one session.
If multiple sessions qualify, report the ambiguity until one can be selected
unambiguously.

The daemon reserves the launch under the existing public handle before
dispatch. Each instruction names that reservation and the worker connection
authorized to execute it. Duplicate delivery cannot launch a second child.
The worker rechecks session usability immediately before spawn. If the
acknowledgement is lost, resolve the reservation or report interruption.
Replaying the command in a fresh session could duplicate its effects.

Preserve batch admission and dependency semantics for jobs. For a fresh
batch, check desktop requirements before accepting the batch and again when
a queued job becomes runnable. If the desktop is unavailable at dispatch,
record a launch failure on the accepted job. Replays of accepted starts
return the recorded result. New work can request the desktop again once it
becomes ready.

On sign-out, worker loss, or loss of a usable desktop during execution, stop
the affected trees, report interruption to their callers and keep captured
output under the existing retention rules. Use platform process ownership
and cleanup on channel loss so a worker crash or daemon restart cannot leave
a GUI test sending input into a later session. Running desktop work counts
toward environment activity. An idle, connected worker alone does not.

After a reboot, the daemon reopens its private state, reconnects and accepts
new headless work. Its existing recovery rules mark previously queued or
running jobs interrupted and retain their records and output. A workflow or
caller can decide whether to retry. [Job contract](../../crates/environment-protocol/src/data/job.rs)

## Delivery and verification

1. **Boot service and distribution.** Share the existing daemon runtime and
   shutdown path across foreground and service entry points. Package the
   service definitions, session launchers and installation/removal steps.
   The release manifest currently publishes Linux x86-64 and Windows x64.
   Add a distributable macOS artifact to the existing native Apple Silicon
   build. Verify checksums and build facts through deployment discovery.
   [Release targets](../../release/metadata.env) · [macOS build](../../.github/workflows/macos.yml)
2. **Protocol and first Windows GUI job.** Implement the local worker,
   status reporting and desktop job dispatch. Carry the requirement from
   the agent-facing tool to envd and the status back to the environment view.
   Bump the shared, exact-match envd data/registration version and align the
   release metadata. Update the fixtures, regenerate the environment and
   public API contracts and their consumers, and coordinate the rollout of
   matching daemons, gateways and clients. [Contract change guide](../documentation/development/changing-contracts.md)
3. **Process and server coverage, Linux and macOS.** Exercise desktop
   process I/O, cancellation and managed-server reuse through the normal
   client entry points. Enable each placement capability on a platform after
   its native session and cleanup tests pass.
4. **Upgrades and migration.** Stage and verify the replacement before
   stopping either role. Restart both from the same installed build and
   reject incompatible workers during their local handshake. On the Windows
   test VM, drain work and disable the old sign-in daemon before transferring
   its state and permissions to the boot service. Verify the existing
   environment ID and a headless job, then enable the worker task and verify
   a GUI job. Retain the former launcher and protected state backup for
   rollback, and allow only one daemon to use that identity at a time.

Acceptance on each supported desktop platform follows one environment from
cold boot through login, session loss and reboot. Run a headless job before
login. Sign in, capture a known test window and drive an input action. Sign
out while a GUI job and a headless job are both running. Verify the GUI
interruption, its retained output and the headless job's successful completion.
After reboot, verify the same environment ID and headless availability
before the next login. Also cover lock/unlock, worker and service crashes,
refusal of the wrong local account, and a container using its original
entrypoint, environment variables and normal stop signal.
