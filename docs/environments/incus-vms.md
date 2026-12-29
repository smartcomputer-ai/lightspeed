# Incus VMs

The included Incus provider creates virtual machines for agents on an
[Incus](https://linuxcontainers.org/incus/) server or cluster. It builds them
from templates that you approve, pauses or stops them when they are idle, and
wakes them when an agent needs them.

The provider is a separate process. It talks to Incus with an HTTPS client
certificate, offers a private controller to Lightspeed, and passes environment
operations on to the daemon inside each VM.

This guide builds an image on a single Incus server, registers the provider, and
creates a first VM. It is for the person who runs the deployment.

## Prepare the host

You need:

- A Linux server with Incus that can run VMs, with a storage pool and working
  guest networking, and enough CPU, memory and disk for the image builder and
  your VMs. The `incus` command must point to the same server that the provider
  will use.
- An Incus client certificate and private key that may manage projects,
  networks, images, profiles and VMs.
- The CA file of the Incus HTTPS endpoint.
- The `lightspeed` command, connected to your runtime.

The runtime's environment gateway must reach the provider, and the provider must
reach Incus and the guest networks. **The daemon inside each VM accepts
connections without authentication.** Keep the guest networks private, and never
expose the provider or the guests to the internet.

## Build the image

A VM image contains the daemon, which must have the same protocol version as your
runtime. On Linux, build both programs from the source of your runtime's release,
for the architecture of the guests:

```bash
cargo build --locked --release -p environment-daemon -p environment-provider-incus
```

You can also take both binaries from the
[release](https://github.com/smartcomputer-ai/lightspeed/releases) and put them
into `target/release/`.

The image builder expects the daemon and its service file in the current
directory. From the root of the checkout:

```bash
LIGHTSPEED_CHECKOUT="$PWD"
LIGHTSPEED_IMAGE_WORKDIR="$(mktemp -d)"
cp target/release/lightspeed-envd "$LIGHTSPEED_IMAGE_WORKDIR/"
cp environments/environment-provider-incus/image/lightspeed-envd.service \
  "$LIGHTSPEED_IMAGE_WORKDIR/"
(
  cd "$LIGHTSPEED_IMAGE_WORKDIR"
  sh "$LIGHTSPEED_CHECKOUT/environments/environment-provider-incus/image/build-image.sh"
)
```

The script starts an Ubuntu 24.04 VM named `lightspeed-dev-image`, installs
common development tools and the daemon, and publishes the result under the
alias `lightspeed-dev-v1`. If it fails, look at the VM that it leaves behind
before you try again.

Write down the fingerprint that the script prints. `incus image info
lightspeed-dev-v1` shows it again. Templates use the fingerprint, not the alias,
so that nobody can change unnoticed what a template creates.

In this image, the daemon runs as an unprivileged user that can write only to
`/workspace` and its state directory. Change the image and the service if your
work needs other software or permissions. If you build the image elsewhere, copy
it to the server or set the provider's `imageServerUrl`.

## Configure and start the provider

Generate the credential with which Lightspeed identifies itself to the provider.
Only the provider's service account may read it:

```bash
umask 077
openssl rand -hex 32 > /run/secrets/lightspeed-provider-credential
```

Create a configuration file such as `/etc/lightspeed/incus-provider.json`:

```json
{
  "controllerListen": "127.0.0.1:19090",
  "credentialFile": "/run/secrets/lightspeed-provider-credential",
  "incus": {
    "mode": "single",
    "endpoints": ["https://incus.internal:8443"],
    "clientCertificatePem": "/run/secrets/incus-client.crt",
    "clientPrivateKeyPem": "/run/secrets/incus-client.key",
    "serverCaPem": "/run/secrets/incus-server-ca.crt",
    "storagePool": "default"
  },
  "envdPort": 19091,
  "network": {
    "deniedEgressCidrs": ["169.254.169.254/32"]
  },
  "templates": [
    {
      "templateId": "dev-small-v1",
      "displayName": "Small development VM",
      "description": "2 vCPU, 4 GiB RAM, 40 GiB disk",
      "imageFingerprint": "<immutable image fingerprint>",
      "cpu": 2,
      "memory": "4GiB",
      "disk": "40GiB",
      "idle": {
        "pauseAfterMs": 1800000,
        "stopAfterMs": 14400000
      }
    }
  ]
}
```

Replace the Incus address, the paths, the storage pool and the fingerprint.

- **`controllerListen`** is loopback here, which works when the environment
  gateway runs on the same host. Otherwise, use a private address that the
  gateway can reach. The provider serves its controller at `/control` and its
  data routes under `/routes`.
- **`credentialFile`** holds at least 32 characters without whitespace. Every
  request to the controller and the data routes must carry it. You can leave it
  out only on a network where nothing but Lightspeed can reach the provider.
- **`idle`** pauses these VMs after 30 minutes without activity and stops them
  after four hours. Leave it out if you want to manage power by hand. See
  [Set an idle policy](power-and-cleanup.md#set-an-idle-policy).
- **`deniedEgressCidrs`** blocks destinations for the VMs, here the metadata
  service of cloud providers. It is not a complete network policy, and it applies to
  all VMs: this provider cannot [restrict a single
  machine](network-access.md). The entries must not overlap the guest networks. The
  provider also separates the networks of different universes.

Start the provider:

```bash
target/release/lightspeed-provider-incus --config /etc/lightspeed/incus-provider.json
```

For a lasting installation, run it under your service manager. It reads the
configuration only at start. On the same host, check:

```bash
curl --fail http://127.0.0.1:19090/health
```

This checks the connection to Incus. It does not prove that the image starts.

The [example configuration](../../environments/environment-provider-incus/config.example.json)
shows more settings, such as an image server and the interval of the idle check.

## Register the provider and bind a universe

Register the provider with your runtime, under an ID of your choice:

```bash
lightspeed environment provider put incus-local \
  --display-name "Local Incus" \
  --controller-endpoint ws://127.0.0.1:19090/control \
  --credential-file /run/secrets/lightspeed-provider-credential
```

The address must be the one that the environment gateway reaches. Lightspeed
connects to it at once and refuses a wrong path or credential. If nothing answers
yet, it accepts the registration and checks again on first use.

Lightspeed never shows the credential again. Without a credential option, `put`
keeps the stored one, and `--clear-credential` removes it. The data routes are
expected at the same address under `/routes`. Pass `--data-route-base` if the
gateway reaches them elsewhere. It must use `wss://` when the controller does.

A universe can use the provider only after you bind it:

```bash
lightspeed --universe development environment binding put incus-local
lightspeed --universe development environment template list
```

The list shows `dev-small-v1`.

## Create a VM

In a universe with access to the provider:

```bash
lightspeed environment create --id build-machine --provider incus-local \
  --template dev-small-v1 --request-id build-machine --display-name "Build machine"
lightspeed environment read build-machine
```

The first VM of a universe takes longer, because the provider also creates an
Incus project and a network for it. The environment is `provisioning` until
Lightspeed has connected to the daemon in the VM, and then `ready`.

To test it, name `build-machine` in a profile with `exec` access and ask the
agent to run a command, as in
[Bring your own compute](bring-your-own-compute.md#run-a-command-from-a-chat).
Commands start in `/workspace`.

When you no longer need the VM, close it. **This deletes the VM and its disk**, so
save the files that you want to keep first:

```bash
lightspeed environment close build-machine
```

## Change templates and access

**To offer a changed image**, add a template with a new ID and the new
fingerprint, set `deprecated: true` on the old one, and restart the provider.
Deprecated templates create no new VMs, and existing VMs keep working. Keep an old
template in the configuration while VMs still use it. A changed `idle` policy
also applies only to new VMs.

Existing VMs keep their files and their daemon. After an upgrade of the runtime
to another protocol version, agents cannot use a VM with the older daemon, and
the error names both versions. Create a new VM from a current image.

**To take a provider away from a universe**, remove the binding:

```bash
lightspeed --universe development environment binding delete incus-local
```

The universe can no longer reach its VMs on the provider, but they keep running
until you close them. To remove the provider completely, close its environments,
delete the bindings, and then run `lightspeed environment provider delete
incus-local`. The Incus projects and networks stay for you to clean up.

## Use an Incus cluster

Set `mode` to `cluster` to use an existing Incus cluster. List HTTPS endpoints of
its members, a storage pool that the eligible members have, and
`clusterNetworkUplink`, the uplink for the managed OVN networks. The provider
must reach the guests on those networks.

A template can set `clusterGroup` to place its VMs in that group. Incus chooses
the member. More endpoints give the provider another way to the cluster's API.
They do not recover a VM whose storage or member is down.

You form and maintain the cluster yourself. Follow the
[cluster guide](../../environments/environment-provider-incus/CLUSTER.md) and the
[example configuration](../../environments/environment-provider-incus/config.cluster.example.json).

## If provisioning fails

`lightspeed environment read ENVIRONMENT_ID` shows a state message with the last
problem.

| Symptom | What to check |
| --- | --- |
| The provider does not start, or `/health` fails | The configuration, the trust and permissions of the Incus certificate, `mode`, and that the endpoint can be reached. |
| Registration is refused | The path `/control`, the credential, and `wss://` for the data route base of a `wss://` controller. |
| `template list` shows nothing | The binding for this universe, and whether the templates are deprecated. |
| Incus does not find the image | Use the fingerprint, and copy the image to the server or set `imageServerUrl`. |
| The first VM of a universe fails while the network is set up | Incus permissions, free subnets, overlaps with `deniedEgressCidrs`, and in a cluster the uplink. |
| The VM starts, but the environment is not ready | The daemon's service in the guest, the architecture of its binary, and the routes from the gateway to the provider and from the provider to port 19091 of the guest. |
| The environment fails and names two protocol versions | The daemon in the image is from another release. Build the image again and create a new VM. |
| A command cannot write outside `/workspace` | The restrictions in the daemon's service file. Change the image if the task needs more access. |
| A VM never pauses | The template's `idle` policy, and [what keeps a machine awake](power-and-cleanup.md#set-an-idle-policy). |
