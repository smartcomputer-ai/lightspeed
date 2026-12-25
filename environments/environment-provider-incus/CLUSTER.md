# Incus cluster operations

How to prepare an Incus cluster for the
[Incus environment provider](README.md), take a member out for maintenance, and
check the result. The provider uses an existing cluster. It does not form,
upgrade, repair, or remove members.

## Prepare the cluster

1. Form one Incus cluster, and make every endpoint in `incus.endpoints`
   reachable over HTTPS with a trusted certificate.
2. Use the same certificate authority for all endpoints. Give the provider a
   restricted client certificate and its key.
3. Create the storage pool named in `incus.storagePool` on every member that may
   hold machines. Local storage works, but then a machine is unavailable while
   its member is offline.
4. Configure OVN, and create the physical or bridge uplink named in
   `incus.clusterNetworkUplink` on every member.
5. Make sure that the provider can route to the addresses of the machines.
6. Assign members to the cluster groups that templates name in `clusterGroup`.
7. Keep `cluster.healing_threshold=0`, and keep automatic rebalancing off. Moving
   a machine should be your decision: its member may hold the only copy of the
   disk.

Start with [`config.cluster.example.json`](config.cluster.example.json).
`GET /health` must list every member with its state.

## Take a member out for maintenance

Stop new machines from being placed on the member. The machines on it keep
running:

```bash
incus cluster set member-a scheduler.instance manual
```

List its machines:

```bash
incus list location=member-a
```

Close or move each of them as you decide. Do not turn on automatic evacuation
instead. After the maintenance, let the member accept machines again:

```bash
incus cluster unset member-a scheduler.instance
```

## Check the cluster

The live tests need a configuration of the provider for your cluster. One of
them only reads the topology and the inventory. Each of the others creates one
machine in the universe `lightspeed-conformance` and deletes it:

```bash
LIGHTSPEED_INCUS_PROVIDER_CONFIG=/absolute/path/provider.json \
  cargo test -p environment-provider-incus --test incus_live -- --ignored
```

Before you use the cluster in production, also test the loss of an endpoint:

1. Create a machine that you can lose, and find its member in the column
   `LOCATION` of `incus list`.
2. Stop the API endpoint that serves the provider.
3. Use files, commands, a terminal, a job, and application ingress through the
   other endpoints. Then close the machine.
4. Repeat this with a template that has a `clusterGroup`, and with a member that
   accepts no new machines.
