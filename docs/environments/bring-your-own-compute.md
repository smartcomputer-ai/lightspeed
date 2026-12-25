# Bring your own compute

Connect a machine that you control, so that agents can work with its files and
run commands on it. The daemon `lightspeed-envd` on the machine dials out to
Lightspeed, so the machine can be behind NAT and needs no open port.

This guide connects a Linux or macOS machine and ends with a chat in which the
agent runs a command there. For other machines, see
[Windows desktops](windows-desktop.md), and
[Kubernetes, systemd and fleets](registered-daemons.md).

## Before you start

You need a running Lightspeed runtime with a model, and the `lightspeed` command
connected to it. [Get started](../getting-started/quickstart.md) sets up both.
This command must print an answer:

```bash
lightspeed chat "Say hello."
```

The examples use the runtime that `./dev.sh` starts, and connect the same
computer. For a runtime on another host, you also need the address of its
environment gateway, and its operator must
[publish the daemon routes](../deployment/self-hosting.md#configure-the-public-edge).

**Commands run as the operating-system user that starts the daemon**, with all
permissions of that user. The working directory does not confine them. Use a
separate user, a container or a VM when the agent must not reach everything that
you can. The machine needs Bash.

## Get the daemon

The daemon and the runtime must speak the same protocol version. A version of the
environments on the [release
page](https://github.com/smartcomputer-ai/lightspeed/releases) and one of the runtime fit
together if their files `release.json` name the same `daemonProtocol`.

- **From source**, for example on macOS: `./dev.sh` has already built the
  daemon. Otherwise, run `cargo build --locked -p environment-daemon`. From the
  root of the checkout, remember where it is:

  ```bash
  LIGHTSPEED_ENVD="$PWD/target/debug/lightspeed-envd"
  ```

- **From a release**: the archives for x86_64 Linux and Windows are on
  [GitHub Releases](https://github.com/smartcomputer-ai/lightspeed/releases).
  Unpack the archive and set `LIGHTSPEED_ENVD` to the path of the program.

`"$LIGHTSPEED_ENVD" --print-build` shows its version and protocol version.

## Create a registration key

A registration key lets new machines join your universe. Generate its secret
into a file that only you can read, and create the key with it:

```bash
mkdir -p "$HOME/lightspeed-machine/workspace"
cd "$HOME/lightspeed-machine"
(umask 077 && lightspeed environment registration-key generate-secret > registration-key)
lightspeed environment registration-key put my-machines \
  --display-name "My machines" --max-active 1 --secret-file registration-key
```

`--max-active 1` allows one open environment for this key. A registration key
is not a runtime token: it cannot call the API.

Then declare the environment. This gives the machine an ID that you choose,
before it connects:

```bash
lightspeed environment declare workstation \
  --key my-machines --registration-name workstation --display-name "My workstation"
```

If the machine is another computer, run these commands where your CLI is
connected, and copy the file `registration-key` to the machine.

## Start the daemon

On the machine, in the shell where you set `LIGHTSPEED_ENVD`:

```bash
"$LIGHTSPEED_ENVD" \
  --gateway-url ws://127.0.0.1:18083/environments/connect \
  --registration-key-file "$HOME/lightspeed-machine/registration-key" \
  --registration-name workstation \
  --cwd "$HOME/lightspeed-machine/workspace" \
  --state-dir "$HOME/lightspeed-machine/state"
```

For a remote runtime, use its URL, such as
`wss://lightspeed.example.com/environments/connect`. The registration name must
be the one that you declared. Leave the daemon running.

In another terminal, check that the machine is connected:

```bash
lightspeed environment list
```

`workstation` has the status `ready`. If it shows `away`, look at the daemon's
output.

The state directory holds the private key with which this machine identifies
itself from now on. Keep it, and give every daemon its own.

## Run a command from a chat

A session can use a machine only if its configuration attaches it. Save this
profile as `workstation.json`:

```json
{
  "profileId": "workstation",
  "displayName": "Workstation agent",
  "config": {
    "features": {
      "environments": {
        "environments": [
          { "environmentId": "workstation", "access": "exec", "default": true }
        ]
      }
    }
  }
}
```

`exec` lets the agent read and edit files and run commands. `default` makes the
machine active in new sessions. Import the profile and give an agent with it a
task:

```bash
lightspeed profile import workstation.json
lightspeed chat --profile workstation \
  "Run pwd and uname -a on the environment and show me the output. Do not change any files."
```

The answer names the directory `lightspeed-machine/workspace` and the operating
system of the machine. Continue the same session in the interactive chat, and see
what each tool returned:

```bash
lightspeed chat --resume --tool-details
```

## Stop and reconnect

Press Ctrl+C in the daemon's terminal. The environment stays open and shows as
`away`. A tool call waits up to two minutes for the machine to return.

Start the daemon again with the same command to reconnect. It uses its own
identity and no longer needs the registration key. You can delete the key file
from the machine and leave out `--registration-key-file`.

## Disconnect the machine for good

```bash
lightspeed environment close workstation
lightspeed environment registration-key revoke my-machines
```

Closing the environment ends the daemon and its right to reconnect. It does not
change anything else on the machine. A closed ID and its state directory cannot
be used again: declare a new ID and start with an empty state directory.

Revoking a key only stops new machines. Those already admitted keep
reconnecting until you close their environments, or revoke the key with
`--close-environments`.

If a secret leaks, replace it with `registration-key rotate`, which prints a new
one, or run `registration-key put` with a new secret file.

## Direct attachment for local development

`./dev.sh` also starts a daemon on your computer, unless you pass `--no-envd`.
It waits for connections at `ws://127.0.0.1:19091/` and works in
`.lightspeed-dev/envd/workspace` in the checkout. To use it, register its
address. This needs no registration key:

```bash
lightspeed environment register ws://127.0.0.1:19091/ \
  --id local-machine --request-id local-machine --display-name "Local machine"
```

Use `local-machine` as the `environmentId` in a profile, as above.

This is an external environment: the runtime dials the daemon. The daemon's
listener has neither authentication nor TLS, so keep it on loopback or a
protected network. Other runtimes refuse external environments unless
`LIGHTSPEED_ALLOW_EXTERNAL_ENVIRONMENTS=true` is set.

## If the connection fails

| What you see | What to check |
| --- | --- |
| The environment stays `away` | The daemon's output, and that it can reach the gateway URL. |
| The daemon keeps retrying and reports the key's limit | Its name is not the declared one, so it counts as another machine. Correct `--registration-name`. |
| The daemon exits with status 3 | The gateway refused it for good: the key is wrong, revoked or expired, or the protocol versions differ. The output names the reason. |
| The daemon exits with status 4 | Its environment was closed. Declare a new one and use an empty state directory. |
| The daemon exits with status 5 | Another daemon runs with the same state directory. |
| Protocol versions differ | Use the daemon from the runtime's release. |
| The signature does not verify | The daemon dialed a host that the gateway does not know as its own, such as `localhost` instead of `127.0.0.1`. Use the gateway's public URL, or add yours to `LIGHTSPEED_ENVIRONMENT_REGISTRATION_URLS`. |
| The daemon refuses a `ws://` URL | Plain `ws://` is only for loopback. Use `wss://`, or `--allow-insecure-gateway` on a private network that you trust. |
| The machine is `ready`, but commands fail to connect | The proxy must forward both `/environments/connect` and `/environments/data` as WebSockets. |
| The daemon cannot start without the key file | Leave out `--registration-key-file` once the machine is registered. |
| The agent has no tool for commands | `lightspeed session read SESSION_ID` must show the environment as attached with `exec`, and as the active one. |
| A command is not found | Check the programs and permissions of the daemon's user, and the working directory. |

## Next

- [Using environments](using-environments.md): access levels, several machines,
  profiles and sub-agents.
- [Processes and jobs](processes-and-jobs.md): longer work and its output.
- [Environment credentials](credentials.md): secrets for commands.
- [Daemon settings](../reference/environment-variables.md#environment-daemon).
