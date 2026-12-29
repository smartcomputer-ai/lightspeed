# Limit what a machine can reach

Each environment has a network setting, which says where the programs on its machine
may connect to. Use it when a machine should reach only the systems that its work
needs, such as one database and a package registry.

| Access | What the programs may reach |
| --- | --- |
| `open` | Everything that the machine can reach anyway. Lightspeed blocks nothing. This is the default. |
| `restricted` | The **destinations** that you list, and nothing else. Without a destination, they reach nothing. |

This works on machines that a provider creates, if the provider can enforce it. On a
machine that somebody connected, Lightspeed only [notes what you
want](#when-nothing-enforces-it).

The setting is about outgoing TCP connections. To let others open an application on a
machine, see [Networking and
ingress](networking-and-ingress.md#open-an-application-on-a-machine).

## See whether a template supports it

```bash
lightspeed environment template read dev-small --provider pods
```

| `network` in the answer | Meaning |
| --- | --- |
| `names` | The provider enforces destinations that are addresses, ranges or names. |
| `addresses` | It enforces addresses and ranges. A destination with a name stays blocked. |
| Missing | It cannot restrict the machines of this template. |

The included Kubernetes provider supports `names`, once its operator has [checked the
cluster](networking-and-ingress.md#check-that-the-cluster-enforces-policies). The
[Incus provider](incus-vms.md) cannot restrict a single machine. Its operator can only
block addresses for all of them.

## Create a restricted machine

```bash
lightspeed environment create --id ledger-box --provider pods --template dev-small \
  --request-id ledger-box --restrict-network \
  --allow ledger=10.20.0.5:5432 --allow packages=registry.npmjs.org
```

The restriction is in place before the first program starts. **If the template cannot
enforce it, the environment fails**, and no open machine appears in its place.
`lightspeed environment read ledger-box` then says why.

- **Nothing is added for you**: no package registries, no Git servers and no web
  services. List what the work needs. The connection between Lightspeed and the machine
  needs no destination.
- **`--allow` takes `NAME=HOST`**, and ports after a colon, separated by commas. An IPv6
  address needs brackets if ports follow: `--allow 'db=[fd00::5]:5432'`.
- **Without `--restrict-network`**, `--allow` only notes a destination. The machine
  stays open.

## Change the network of a machine

You can change it while the machine runs. It does not restart:

```bash
lightspeed environment network allow ledger-box tracker \
  --host tracker.example.com --description "Issue tracker"
lightspeed environment network allow ledger-box ledger --host 10.20.0.5 --port 5432 --port 5433
lightspeed environment network remove ledger-box packages
lightspeed environment network restrict ledger-box
```

`network open` blocks nothing any more and keeps the list. `network allow` replaces the
destination that has this name already, unless you add `--create-only`.

| Part of a destination | What you can use |
| --- | --- |
| Name | Letters, digits, `_`, `.`, `:` and `-`, up to 128 of them, with a letter or digit first. Two destinations may have the same host. Give each use one of its own, so that you can remove one without cutting off the other. |
| `--host` | A DNS name, `*.example.com` for everything below a name, an IP address, or a range such as `10.20.0.0/16`. Lowercase, without `https://` or a path. A range starts at its first address. |
| `--port` | A TCP port. Repeat it for several, up to 64. Without it, the port is 443. |
| `--description` | What it is for. |

An environment has up to 500 destinations. Connections that are open already may
continue after you remove their destination.

## Check that it works

```bash
lightspeed environment network show ledger-box
```

| It begins with | Meaning |
| --- | --- |
| `Open` | Lightspeed blocks nothing. The destinations only say what the machine is meant to reach. |
| `Restricted and enforced` | The provider reports that the restriction is in place. |
| `Restricted, but the latest change is pending` | The rules from before the change are still in place. Lightspeed tries again until the provider has applied it. |
| `Restricted, but NOT ENFORCED` | The machine can still connect to other addresses. The reason follows. |

While the restriction is enforced, each destination has a state:

| State | Meaning |
| --- | --- |
| `active` | The rule is in place. |
| `pending` | Not applied yet, and blocked until then. |
| `blocked` | It could not be applied. The message says why. |

**An error never opens a restricted machine.** What cannot be applied stays blocked.

These are the reports of the provider. To be sure, ask an agent with `exec` access to
try one listed address and one other:

```bash
curl -sS -o /dev/null --max-time 5 https://tracker.example.com && echo reachable
curl -sS -o /dev/null --max-time 5 https://example.com || echo blocked
```

## When nothing enforces it

Lightspeed stores the setting and shows it as not enforced in two cases:

- **Somebody connected the machine.** Commands there run as the same user as the
  Lightspeed daemon, so an agent could undo a rule.
- **The provider cannot restrict the machine**, and you did so after it was created.

The list is still useful. It tells whoever runs the firewall what the machine has to
reach.

## Know the limits

- **The rules of the installation come first.** A destination never opens what the
  operator of the provider or a firewall blocks. It has to be allowed in each of these
  places.
- **Names depend on the provider.** Some know only addresses, and some cannot do
  `*.example.com`. The provider for Kubernetes opens the addresses behind a name, with
  [these consequences](networking-and-ingress.md#names).
- **A listed destination is open for everything.** A program can send any file and any
  [secret](variables.md) of the machine there.
- **It is not a complete protection against data that leaves the machine.** Name
  lookups can still carry small amounts, for example.

## Use the API

`environments/network/update` changes the access, sets destinations and removes others
in one request. Either all of it is applied or nothing, and what you do not name stays:

```json
{
  "environmentId": "ledger-box",
  "access": "restricted",
  "destinations": {
    "ledger": { "host": "10.20.0.5", "ports": [5432], "description": "Ledger database" }
  },
  "removeDestinations": ["packages"]
}
```

`"createOnly": true` refuses the request if one of the destinations to set exists.
`environments/network/read` returns the setting. `enforcement.status` is `enforced`,
`pending` or `notEnforced`, and is left out while the network is open.

`environments/create` takes a `network` with `access` and `destinations`. See the
[API reference](../../api/contract/api-reference.md).

## If a program cannot connect

| Symptom | What to check |
| --- | --- |
| A new environment fails and names the restricted network | The template cannot enforce it. Choose another template, or ask the operator of the provider. |
| A listed destination does not answer | `lightspeed environment network show`: the port, and the state and message of the destination. Then the firewall between the machine and the destination. |
| A download fails although its host is listed | Many services send downloads from another host. Look at the error or the redirect, and list that host too. |
| A destination is `blocked` | The message beside it. Often the provider does not support the name, or its operator has not allowed the address. |
| The change is `pending` for a long time | The message, and whether the provider can be reached. |
| A restricted machine still reaches everything | The network is shown as not enforced. |
