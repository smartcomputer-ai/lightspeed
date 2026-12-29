# Run registered daemons

Run `lightspeed-envd` as a Kubernetes workload or a systemd service, so that
machines connect to Lightspeed by themselves. Each daemon dials out to the
environment gateway. Your scheduler or hypervisor controls the machines' power
and lifetime. To connect a single machine by hand first, follow
[Bring your own compute](bring-your-own-compute.md).

## Decide how long an identity lives

A daemon keeps its identity in its state directory. Store that directory for as
long as the machine should stay the same environment:

| Deployment | Key mode | State directory | When the environment is closed |
| --- | --- | --- | --- |
| StatefulSet, one environment per pod ordinal | `persistent` | A PersistentVolumeClaim per pod | `--on-closed=park` |
| Deployment, interchangeable pods | `ephemeral` | An `emptyDir` that ends with the pod | `--on-closed=park` |
| systemd on a VM | `persistent` | `/var/lib/lightspeed-envd` on the VM's disk | Exit, and do not restart |

Give each daemon its own state directory, outside its working directory. If two
daemons share one identity, the newer connection replaces the older. Keep state
directories out of images and shared volumes. Use a local disk, not a network
file share: the daemon keeps an SQLite database there, and a second daemon on
the same directory refuses to start.

Commands have the permissions of the daemon's user, and file tools can read what
that user can read. The examples below therefore set
`automountServiceAccountToken: false`, because an agent could otherwise read the
pod's Kubernetes token. See
[Choose the access level](using-environments.md#choose-the-access-level).

## Prepare the key and the gateway URL

Use one registration key for each group of daemons. Generate its secret, or let
your secret store generate it, and create the key from the same value. For a
StatefulSet of three pods:

```bash
(umask 077 && lightspeed environment registration-key generate-secret > registration-key)
lightspeed environment registration-key put ci-runners \
  --display-name "CI runners" --mode persistent --max-active 5 \
  --secret-file ./registration-key

kubectl -n lightspeed-runners create secret generic lightspeed-envd-key \
  --from-file=registration-key=./registration-key
```

`put` creates the key or updates its settings and secret, so a pipeline can
repeat it. A changed secret replaces the previous one at once. The mode cannot
change, and a revoked key cannot be used again: choose a new key ID for that.
To let Lightspeed generate the secret instead, use `registration-key create`,
which prints it once.

Set `--max-active` to the number of replicas plus room for a rollout, so that a
leaked key cannot add more machines than you expect. For a persistent key,
`--offline-close-after` closes environments whose daemon stays away that long,
for example `12h` or `30d`. This suits a fleet whose volumes you delete when you
scale down.

Create the key before you start the daemons. A daemon with an unknown key exits,
and depends on its supervisor to start it again. The daemon sends the key only
until it is admitted for the first time. After that, it reconnects with its own
identity, also when you rotate or revoke the key.

Mount the key alone in a directory of its own, as in the manifests below. File
tools then refuse the whole directory. Commands can still read it.

Daemons dial `wss://<public host>/environments/connect`, which the public edge
must [forward to the environment gateway](../deployment/self-hosting.md#configure-the-public-edge).
In the same Kubernetes cluster as the runtime, they can dial the environment
gateway's Service instead:

1. On the process with the `environment-gateway` role, add the URL inside the
   cluster to `LIGHTSPEED_ENVIRONMENT_REGISTRATION_URLS`, for example
   `ws://lightspeed-environment-gateway.lightspeed.svc.cluster.local:18083/environments/connect`.
   Daemons sign the origin that they dial, and the gateway accepts only origins
   that it knows.
2. Set `LIGHTSPEED_ENVD_ALLOW_INSECURE_GATEWAY=true` on the daemons if the URL
   is plain `ws://`. The registration key and all data then cross the cluster
   network unencrypted, so restrict that path with a network policy.

The Service can have several environment gateway replicas behind it. See
[Run several gateway replicas](networking-and-ingress.md#run-several-gateway-replicas).

## Provide the daemon binary

Use a daemon that speaks the protocol of your runtime: `daemonProtocol` in the file
`release.json` of both versions must be equal. The versions `environments-v…` on the
[release page](https://github.com/smartcomputer-ai/lightspeed/releases) include binaries
for x86_64 Linux and Windows. The examples use the static Linux binary. Install
it together with the tools that your agents need, including Bash.

In containers, upgrade by rolling out an image with the new daemon. Leave
`LIGHTSPEED_ENVD_AUTO_UPGRADE` off there: it replaces the executable in place,
which a read-only root file system forbids and a new pod undoes. If the workload
image should not contain the daemon, copy the binary from an init container, as
the Deployment example below does. For upgrades outside containers, see
[Let daemons download the new build](../deployment/upgrades-and-recovery.md#let-daemons-download-the-new-build).

### Offer installed agents and MCP servers

A machine can also offer
[installed agents](../using-lightspeed/sessions-and-runs.md#run-an-installed-agent-on-an-environment),
such as Codex, and MCP servers that run on the machine. Install the programs in
the image or on the VM. Then describe how to start them in `servers.json` in the
daemon's state directory: agents under `agentServers`, MCP servers under
`mcpServers`. The
[protocol reference](../reference/environment-protocol.md#configured-servers)
shows the format.

Give them their credentials on the machine, or as [variables](variables.md) of the
environment, which they get at their start. If two agents of the same kind need
different accounts, set two variables, and let `envFrom` say [which one each
reads](variables.md#use-two-accounts-on-one-machine).

Restart the daemon to apply changes. This ends running server processes. A
session with an installed agent then continues only if the agent can load the
saved conversation, and an MCP server starts again without its earlier
[state](../reference/environment-protocol.md#state-of-an-mcp-server-per-session).
Each session runs its own process of an MCP server, so a definition must be safe
to run several times at once.

## Run a StatefulSet with persistent identities

Each pod keeps its identity on its own volume. A rolling restart, a node
drain, or a crash brings the pod back with the same volume, so it reconnects
as the same environment. While a pod is gone, its environment stays open with the
status `away`, and a tool call waits up to two minutes for it to return.

```yaml
apiVersion: apps/v1
kind: StatefulSet
metadata:
  name: lightspeed-runner
  namespace: lightspeed-runners
spec:
  serviceName: lightspeed-runner
  replicas: 3
  podManagementPolicy: Parallel
  selector:
    matchLabels:
      app: lightspeed-runner
  template:
    metadata:
      labels:
        app: lightspeed-runner
    spec:
      # No Kubernetes API token in the pod: file tools could read it.
      automountServiceAccountToken: false
      terminationGracePeriodSeconds: 30
      securityContext:
        runAsNonRoot: true
        runAsUser: 10001
        runAsGroup: 10001
        fsGroup: 10001
      containers:
        - name: envd
          # Your tools plus lightspeed-envd at /usr/local/bin.
          image: registry.example.com/lightspeed-runner:2026.10.1
          command:
            - /bin/sh
            - -c
            - mkdir -p /data/workspace && exec /usr/local/bin/lightspeed-envd
          env:
            - name: POD_NAME
              valueFrom:
                fieldRef:
                  fieldPath: metadata.name
            - name: LIGHTSPEED_ENVD_GATEWAY_URL
              value: wss://lightspeed.example.com/environments/connect
            - name: LIGHTSPEED_ENVD_REGISTRATION_KEY_FILE
              value: /etc/lightspeed-envd/registration-key
            - name: LIGHTSPEED_ENVD_REGISTRATION_NAME
              value: $(POD_NAME)
            - name: LIGHTSPEED_ENVD_REGISTRATION_METADATA
              value: '{"k8s.pod":"$(POD_NAME)"}'
            # The daemon key lives here: on the pod's own volume.
            - name: LIGHTSPEED_ENVD_STATE_DIR
              value: /data/state
            - name: LIGHTSPEED_ENVD_CWD
              value: /data/workspace
            - name: LIGHTSPEED_ENVD_ON_CLOSED
              value: park
          securityContext:
            allowPrivilegeEscalation: false
          volumeMounts:
            - name: data
              mountPath: /data
            - name: registration-key
              mountPath: /etc/lightspeed-envd
              readOnly: true
      volumes:
        - name: registration-key
          secret:
            secretName: lightspeed-envd-key
            defaultMode: 0440
  volumeClaimTemplates:
    - metadata:
        name: data
      spec:
        accessModes: ["ReadWriteOnce"]
        resources:
          requests:
            storage: 20Gi
```

Each pod registers under its pod name and records it as metadata. Use that to
find the environment ID for a profile:

```bash
lightspeed environment list --registration-key ci-runners --metadata k8s.pod=lightspeed-runner-0
```

The ID stays the same for as long as the pod's volume exists. To choose the IDs
yourself, before the pods exist, declare the environments as described below.

Scaling down leaves the volume and the environment in place. When you scale up
again with the same volume, the pod reconnects as the same environment. If you
delete the volume, close the environment, or let `--offline-close-after` close
it. When the environment of a running pod is closed, `--on-closed=park` keeps
the pod idle. Delete the pod and its volume to get a new identity.

## Declare fixed machines before their daemons register

A registered environment normally appears when its daemon connects for the first
time, with an ID that Lightspeed chooses. For a fixed set of machines, declare
each environment in advance, with an ID that you choose:

```bash
lightspeed environment registration-key put ci-runners \
  --display-name "CI runners" --mode persistent --max-active 3 --declared-only \
  --secret-file ./registration-key

for i in 0 1 2; do
  lightspeed environment declare "runner-$i" \
    --key ci-runners --registration-name "lightspeed-runner-$i"
done
```

The environment exists at once and shows as `away`. Profiles can already refer to
its ID, and you can set its [variables](variables.md). The first daemon that uses the
key and the declared name takes the environment, and from then on reconnects with its
own identity. The daemon's name is `LIGHTSPEED_ENVD_REGISTRATION_NAME`: the pod name
in the StatefulSet above, and the host name in the systemd unit below.

You can repeat a declaration to change its display name or metadata. The key and
the registration name of an environment cannot change. Close it and declare a
new one instead.

### Admit only declared machines

With `--declared-only`, a machine that arrives before its declaration tries
again until the declaration exists. Without it, that machine gets an environment
with an ID chosen by Lightspeed. To move it to a declared ID, close that
environment and start the daemon with an empty state directory.

### Replace a machine that lost its identity

A machine that loses its state directory gets a new identity. It then keeps
trying to connect, because the declared environment belongs to the old one. Stop
the old daemon, and release the environment:

```bash
lightspeed environment release runner-1
```

This disconnects the old daemon. The environment keeps its ID, its variables and the
profiles that refer to it, and the waiting machine takes it with its next attempt. Do
not start the old daemon with the key again, because it could take the environment
back.

### Limits of a declaration

Any daemon that has the key's secret and the declared name can take an
environment that no daemon has taken yet. Use one key per group of machines that
you trust equally. Each declaration counts toward `--max-active` from the start.
`--offline-close-after` does not close a declaration that still waits for its
first daemon. When you close a declared environment, its registration name is
free for a new declaration with another ID.

## Run a Deployment with ephemeral identities

For interchangeable workers, give each pod a new identity in an `emptyDir`, and
use an ephemeral key. When a pod stops in the normal way, its environment closes
at once. When a pod disappears, its environment closes after the key's grace
period: five minutes, unless you set `--grace`. Each new pod is a new environment
with a new ID. Find these environments by key or metadata instead of naming them
in profiles.

This example also has a read-only root file system and copies the daemon from an
init container:

```yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: lightspeed-sandbox
  namespace: lightspeed-runners
spec:
  replicas: 4
  selector:
    matchLabels:
      app: lightspeed-sandbox
  template:
    metadata:
      labels:
        app: lightspeed-sandbox
    spec:
      automountServiceAccountToken: false
      terminationGracePeriodSeconds: 30
      securityContext:
        runAsNonRoot: true
        runAsUser: 10001
        runAsGroup: 10001
        fsGroup: 10001
      initContainers:
        - name: install-envd
          # A small image holding /lightspeed-envd and a cp binary.
          image: registry.example.com/lightspeed-envd:2026.10.1
          command: ["cp", "/lightspeed-envd", "/opt/lightspeed/bin/lightspeed-envd"]
          volumeMounts:
            - name: envd-bin
              mountPath: /opt/lightspeed/bin
      containers:
        - name: workload
          image: registry.example.com/sandbox-tools:2026.10.1
          command: ["/opt/lightspeed/bin/lightspeed-envd"]
          env:
            - name: POD_NAME
              valueFrom:
                fieldRef:
                  fieldPath: metadata.name
            - name: LIGHTSPEED_ENVD_GATEWAY_URL
              value: wss://lightspeed.example.com/environments/connect
            - name: LIGHTSPEED_ENVD_REGISTRATION_KEY_FILE
              value: /etc/lightspeed-envd/registration-key
            - name: LIGHTSPEED_ENVD_REGISTRATION_NAME
              value: $(POD_NAME)
            # The identity ends with the pod.
            - name: LIGHTSPEED_ENVD_STATE_DIR
              value: /var/lib/lightspeed-envd
            - name: LIGHTSPEED_ENVD_CWD
              value: /workspace
            - name: LIGHTSPEED_ENVD_ON_CLOSED
              value: park
          securityContext:
            readOnlyRootFilesystem: true
            allowPrivilegeEscalation: false
          volumeMounts:
            - name: envd-bin
              mountPath: /opt/lightspeed/bin
              readOnly: true
            - name: state
              mountPath: /var/lib/lightspeed-envd
            - name: workspace
              mountPath: /workspace
            - name: tmp
              mountPath: /tmp
            - name: registration-key
              mountPath: /etc/lightspeed-envd
              readOnly: true
      volumes:
        - name: envd-bin
          emptyDir: {}
        - name: state
          emptyDir: {}
        - name: workspace
          emptyDir: {}
        - name: tmp
          emptyDir: {}
        - name: registration-key
          secret:
            secretName: lightspeed-envd-sandbox-key
            defaultMode: 0440
```

Create its key with `--mode ephemeral`, and with a `--max-active` that covers the
replicas and the extra pods of a rollout. An `emptyDir` survives a container
restart inside the same pod, so a daemon that crashes comes back as the same
environment if it returns within the grace period. After its environment is
closed, the pod stays idle. Delete it, and the Deployment starts a new one with a
new identity.

## Run a systemd unit on a VM

Run the daemon as a dedicated user. It needs outbound connections only. The VM
keeps its identity on its own disk, so it reconnects as the same environment
after a restart. While the VM is powered off, tool calls wait up to two minutes
and then fail. Lightspeed never tries to start it.

Install the binary at `/usr/local/bin/lightspeed-envd`, create the
`lightspeed-envd` user and the working directory, and put the key in
`/etc/lightspeed-envd/registration-key`, owned by that user with mode
`0600`. Then create `/etc/lightspeed-envd/envd.env`:

```bash
LIGHTSPEED_ENVD_GATEWAY_URL=wss://lightspeed.example.com/environments/connect
LIGHTSPEED_ENVD_REGISTRATION_KEY_FILE=/etc/lightspeed-envd/registration-key
LIGHTSPEED_ENVD_STATE_DIR=/var/lib/lightspeed-envd
LIGHTSPEED_ENVD_CWD=/srv/lightspeed/workspace
```

and `/etc/systemd/system/lightspeed-envd.service`:

```ini
[Unit]
Description=Lightspeed environment daemon
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=lightspeed-envd
Group=lightspeed-envd
EnvironmentFile=/etc/lightspeed-envd/envd.env
Environment=LIGHTSPEED_ENVD_REGISTRATION_NAME=%H
ExecStart=/usr/local/bin/lightspeed-envd
Restart=always
RestartSec=5
# 3: registration refused for good; 4: environment closed, identity spent;
# 5: another daemon with the same identity took over. Restarting cannot help.
RestartPreventExitStatus=3 4 5
StateDirectory=lightspeed-envd
StateDirectoryMode=0700
WorkingDirectory=/srv/lightspeed/workspace
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=strict
ReadWritePaths=/srv/lightspeed/workspace

[Install]
WantedBy=multi-user.target
```

Enable it with `systemctl enable --now lightspeed-envd`. The VM registers under
its host name. If the key is refused or the environment was closed, the unit
stays failed instead of restarting, and `journalctl -u lightspeed-envd` names the
reason. A closed environment cannot return: start again with an empty state
directory.

`ProtectSystem=strict` keeps the executable read-only, so upgrade it with your
package or configuration management. The daemon can also upgrade itself when the
gateway moves to a new protocol version. For that, install it in a directory
listed in `ReadWritePaths`, set `LIGHTSPEED_ENVD_AUTO_UPGRADE=true`, and publish
the download as described in
[Let daemons download the new build](../deployment/upgrades-and-recovery.md#let-daemons-download-the-new-build).

## If a fleet misbehaves

| Symptom | What to check |
| --- | --- |
| A pod restarts in a loop with status 3 | The key is invalid, revoked, or expired, or the gateway speaks another protocol version. The log names the reason. |
| New pods never register, and their logs report the key's capacity | The key has reached `--max-active`. The daemon keeps retrying. Raise the limit with `registration-key put`, or close environments that the key admitted. |
| A daemon keeps retrying and logs that no environment is declared for its registration name | Its key admits only declared machines. Declare an environment with that name, or correct `LIGHTSPEED_ENVD_REGISTRATION_NAME`. |
| A daemon keeps retrying and logs that its environment is bound to another daemon identity | The machine lost its state directory, or two machines use one name. Release the environment for a replacement. Give a second machine its own name and declaration. |
| A declared environment stays `away` while its machine registers under another ID | The daemon's name does not match the declaration, or it registered before the declaration existed. Close the stray environment, fix the name, and restart the daemon with a fresh state directory. |
| A pod logs that its environment is closed and stays idle | The environment was closed and the pod parked. Delete the pod, and for a StatefulSet its volume. |
| Two pods take turns connecting, one exits with status 5 | Both use one state directory. Give every pod its own volume. |
| Registration is refused because the signature does not verify | The URL the daemon dials is not the public base URL or one of `LIGHTSPEED_ENVIRONMENT_REGISTRATION_URLS`. |
| The daemon refuses a `ws://` gateway URL | Set `LIGHTSPEED_ENVD_ALLOW_INSECURE_GATEWAY=true`, or use `wss://`. |
| Pods connect but commands cannot route | Check that the edge upgrades WebSockets for both `/environments/connect` and `/environments/data`. With replicas, check direct peer URLs and the shared gateway token. |
| Closed environments of an ephemeral fleet accumulate | Closed registered environments stay listed, because a spent identity can never return. `lightspeed environment list` leaves them out unless you pass `--include-closed`. |

The [environment-variable reference](../reference/environment-variables.md#environment-daemon)
lists every daemon setting.
