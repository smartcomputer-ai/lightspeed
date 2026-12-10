import { createServer, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { addressAllowed, createOutboundFetch, NO_PRIVATE_NETWORKS, OutboundRefused, parsePrivateNetworks } from "./outbound-fetch.js";

describe("private networks", () => {
  it("parses host names, addresses and ranges, and rejects anything else", () => {
    const allowed = parsePrivateNetworks(" localhost, 10.1.2.3 ,192.168.0.0/16, [::1], fd00::/8 ");
    expect([...allowed.hosts]).toEqual(["localhost"]);
    expect(allowed.addresses.check("10.1.2.3", "ipv4")).toBe(true);
    expect(allowed.addresses.check("192.168.44.1", "ipv4")).toBe(true);
    expect(allowed.addresses.check("::1", "ipv6")).toBe(true);
    expect(allowed.addresses.check("fd12::1", "ipv6")).toBe(true);
    expect(parsePrivateNetworks(undefined).hosts.size).toBe(0);
    expect(() => parsePrivateNetworks("10.0.0.0/33")).toThrow(/invalid CIDR/);
    expect(() => parsePrivateNetworks("host name")).toThrow(/invalid entry/);
  });

  it("refuses private, loopback, link-local, CGNAT, unspecified and multicast addresses", () => {
    for (const address of ["127.0.0.1", "10.1.2.3", "172.16.0.1", "192.168.1.1", "100.64.0.1", "169.254.169.254", "0.0.0.0", "224.0.0.1", "::", "::1", "fd00::1", "fe80::1", "ff02::1", "::ffff:127.0.0.1", "::ffff:a9fe:a9fe",
      // IPv6 forms that reach an embedded IPv4 address, and site-local.
      "64:ff9b::a00:1", "64:ff9b::a9fe:a9fe", "64:ff9b:1::7f00:1", "2002:7f00:1::1", "2002:a9fe:a9fe::", "::7f00:1", "::127.0.0.1", "::2", "fec0::1"]) {
      expect(addressAllowed(address, NO_PRIVATE_NETWORKS), address).toBe(false);
    }
    for (const address of ["93.184.216.34", "2606:4700::1", "::ffff:93.184.216.34", "64:ff9b::5db8:d822", "2002:5db8:d822::1"]) {
      expect(addressAllowed(address, NO_PRIVATE_NETWORKS), address).toBe(true);
    }
    expect(addressAllowed("10.9.8.7", parsePrivateNetworks("10.0.0.0/8"))).toBe(true);
    expect(addressAllowed("::1", parsePrivateNetworks("::1"))).toBe(true);
  });
});

describe("outbound fetch", () => {
  let server: Server;
  let port: number;
  beforeAll(async () => {
    server = createServer((request, response) => {
      if (request.url === "/redirect") {
        response.writeHead(302, { location: "/ok" }).end();
        return;
      }
      response.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify({ ok: true }));
    });
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
    port = (server.address() as AddressInfo).port;
  });
  afterAll(() => new Promise<void>((resolve) => server.close(() => resolve())));

  it("refuses a private address and plain http unless it is listed", async () => {
    await expect(createOutboundFetch()(`http://127.0.0.1:${port}/ok`)).rejects.toBeInstanceOf(OutboundRefused);
    await expect(createOutboundFetch()(`https://127.0.0.1:${port}/ok`)).rejects.toThrow(/private address/);
    const response = await createOutboundFetch(parsePrivateNetworks("127.0.0.1"))(`http://127.0.0.1:${port}/ok`);
    expect(await response.json()).toEqual({ ok: true });
  });

  it("checks the addresses a host name resolves to", async () => {
    const refused = await createOutboundFetch()(`https://localhost:${port}/ok`).catch((error: unknown) => error);
    expect((refused as { cause?: unknown }).cause).toBeInstanceOf(OutboundRefused);
    const viaName = await createOutboundFetch(parsePrivateNetworks("localhost"))(`http://localhost:${port}/ok`);
    expect(viaName.status).toBe(200);
    const viaRange = createOutboundFetch(parsePrivateNetworks("127.0.0.0/8,::1"));
    await expect(viaRange(`http://localhost:${port}/ok`)).rejects.toThrow(/must use https/);
  });

  it("does not follow redirects", async () => {
    await expect(createOutboundFetch(parsePrivateNetworks("127.0.0.1"))(`http://127.0.0.1:${port}/redirect`)).rejects.toThrow();
  });
});
