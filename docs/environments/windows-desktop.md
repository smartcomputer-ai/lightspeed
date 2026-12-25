# Run envd on a Windows desktop

Run `lightspeed-envd.exe` in a signed-in Windows session to let agents use a
Windows workstation or VM. Commands run with the permissions of that account,
and programs with a user interface appear on its desktop.

You need a runtime that the Windows machine can reach over the network, and the
`lightspeed` command connected to it on any computer. The runtime's operator
must [publish the daemon routes](../deployment/self-hosting.md#configure-the-public-edge)
and give you the gateway URL, such as
`wss://lightspeed.example.com/environments/connect`.

## Create a key and declare the machine

On the computer with the `lightspeed` command:

```bash
(umask 077 && lightspeed environment registration-key generate-secret > registration-key.txt)
lightspeed environment registration-key put windows-desktops \
  --display-name "Windows desktops" --max-active 1 --secret-file registration-key.txt
lightspeed environment declare windows-desktop \
  --key windows-desktops --registration-name windows-desktop
```

The machine now has the environment ID `windows-desktop`, which profiles can
use. Choose other names as you like. For several machines, raise `--max-active`
and declare each one.

## Install the daemon

1. Sign in to the Windows x64 machine with the account that the agent will use.
   For your own development, this can be your usual account. On a shared machine
   or a test VM, use a standard account that has only the files and programs
   that the work needs.
2. Download `lightspeed-envd-<version>-x86_64-pc-windows-msvc.tar.gz` from the
   [release](https://github.com/smartcomputer-ai/lightspeed/releases) that your
   runtime uses. Extract `lightspeed-envd.exe` into
   `%LOCALAPPDATA%\Lightspeed\envd\bin`.
3. Copy the key file to
   `%LOCALAPPDATA%\Lightspeed\envd\registration-key.txt`. If you create it with
   an editor instead, save the secret alone, as UTF-8 without a BOM.

Check the program in PowerShell. It prints its version and protocol version:

```powershell
& "$env:LOCALAPPDATA\Lightspeed\envd\bin\lightspeed-envd.exe" --print-build
```

## Start the daemon

Save this script as `%LOCALAPPDATA%\Lightspeed\envd\Start-Envd.ps1`. Replace the
gateway URL with yours. The agent works in a new `workspace` directory and its
file tools cannot leave it. Set `$workspace` to an existing checkout if you want
that instead, and keep the key and the `state` directory outside it.

```powershell
$ErrorActionPreference = 'Stop'
$base = Join-Path $env:LOCALAPPDATA 'Lightspeed\envd'
$name = 'windows-desktop'
$workspace = Join-Path $base 'workspace'
$keyFile = Join-Path $base 'registration-key.txt'
New-Item -ItemType Directory -Force -Path $workspace | Out-Null

$envdArgs = @(
    '--gateway-url', 'wss://lightspeed.example.com/environments/connect'
    '--registration-name', $name
    '--cwd', $workspace
    '--fs-root', $workspace
    '--state-dir', (Join-Path $base 'state')
)
if (Test-Path -LiteralPath $keyFile) {
    $envdArgs += @('--registration-key-file', $keyFile)
}

& (Join-Path $base 'bin\lightspeed-envd.exe') @envdArgs
exit $LASTEXITCODE
```

Run it from PowerShell and leave the window open:

```powershell
& "$env:LOCALAPPDATA\Lightspeed\envd\Start-Envd.ps1"
```

On the other computer, `lightspeed environment list` shows `windows-desktop` as
`ready`. Now delete the key file from the machine and keep the `state`
directory. The daemon uses the identity in that directory from then on.

## Verify the machine

Save this profile as `windows-desktop.json`:

```json
{
  "profileId": "windows-desktop",
  "config": {
    "features": {
      "environments": {
        "environments": [
          { "environmentId": "windows-desktop", "access": "exec", "default": true }
        ]
      }
    }
  }
}
```

```bash
lightspeed profile import windows-desktop.json
lightspeed chat --profile windows-desktop \
  "Run whoami and Get-Location in PowerShell and show me the output."
```

The output names the account that runs the daemon and the directory in
`$workspace`.

Commands run in PowerShell 7 if it is installed, and otherwise in Windows
PowerShell. The agent can also choose Git Bash if Git for Windows is installed.
Restart the daemon after you install a shell.

If your work needs a program with a user interface, test one action in it. For
example, let the agent start the program and check the title of its window with
your automation tool.

## Start at sign-in

Press Ctrl+C in the PowerShell window first. Then open **Task Scheduler → Create
Task**:

| Tab | Setting |
| --- | --- |
| General | Name the task `Lightspeed envd`. Select the account that ran the script, and choose **Run only when user is logged on**. Leave **Run with highest privileges** off. |
| Triggers | Choose **At log on → Specific user**, and select the same account. |
| Actions | Choose **Start a program**. The program is `powershell.exe`, with the arguments `-NoProfile -File "C:\Users\YOURNAME\AppData\Local\Lightspeed\envd\Start-Envd.ps1"`. Use the full path of this account. |
| Settings | Turn off **Stop the task if it runs longer than**. If the task is already running, choose **Do not start a new instance**. |

Choose **Run** on the task, check that `windows-desktop` becomes `ready` again,
and repeat the test. If it does not start, end the task and run the script in
PowerShell to see the error.

The daemon ends when you sign out, and the environment shows as `away`. After a
restart, it connects at the next sign-in of that account.

A locked desktop, or one whose Remote Desktop client is closed, can block screen
capture and input although the daemon is connected. Test this case if your work
needs it.

## Update the daemon

`lightspeed-envd upgrade` does not work on Windows. Stop the
daemon, replace `lightspeed-envd.exe` with the one from the new release, and
start it again with the same `state` directory.
