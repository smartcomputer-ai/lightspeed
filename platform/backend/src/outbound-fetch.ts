import { lookup as dnsLookup, type LookupAddress } from "node:dns";
import { BlockList, isIP } from "node:net";
import { Agent } from "undici";

/// A `fetch` for URLs a user supplied (an MCP server, the authorization
/// server it names). Every request in the MCP sign-in flow goes through one.
export type OutboundFetch = (url: string | URL, init?: RequestInit) => Promise<Response>;

/// The private destinations an operator allows: host names matched exactly,
/// and addresses or CIDR ranges. Nothing is allowed by default.
export interface PrivateNetworks {
  hosts: ReadonlySet<string>;
  addresses: BlockList;
}

/// A refused destination. A `TypeError`, like any other network failure, so
/// discovery helpers stop instead of falling back to another URL.
export class OutboundRefused extends TypeError {}

const TIMEOUT_MS = 10_000;

/// Addresses a user-supplied URL must not reach: loopback, RFC 1918 private,
/// link-local, unique-local, carrier-grade NAT, unspecified and multicast.
/// IPv6 forms that carry an IPv4 address are judged as that address (see
/// `embeddedIpv4`); the deprecated IPv4-compatible range (`::/96`, which also
/// holds `::` and `::1`), site-local and local-use NAT64, whose embedding the
/// operator chooses, are refused whole.
const PRIVATE_RANGES = (() => {
  const list = new BlockList();
  for (const [network, prefix] of [
    ["0.0.0.0", 8], ["10.0.0.0", 8], ["100.64.0.0", 10], ["127.0.0.0", 8],
    ["169.254.0.0", 16], ["172.16.0.0", 12], ["192.168.0.0", 16], ["224.0.0.0", 4],
  ] as const) list.addSubnet(network, prefix, "ipv4");
  for (const [network, prefix] of [
    ["::", 96], ["64:ff9b:1::", 48], ["fc00::", 7], ["fe80::", 10], ["fec0::", 10], ["ff00::", 8],
  ] as const) list.addSubnet(network, prefix, "ipv6");
  return list;
})();

/// Parses `LIGHTSPEED_PLATFORM_OAUTH_PRIVATE_NETWORKS`: comma-separated host
/// names, IP addresses or CIDR ranges.
export function parsePrivateNetworks(value: string | undefined): PrivateNetworks {
  const hosts = new Set<string>();
  const addresses = new BlockList();
  for (const raw of value?.split(",") ?? []) {
    const entry = unbracket(raw.trim().toLowerCase());
    if (!entry) continue;
    const slash = entry.indexOf("/");
    if (slash >= 0) {
      const network = entry.slice(0, slash);
      const prefix = Number(entry.slice(slash + 1));
      const family = isIP(network);
      if (!family || !/^\d+$/.test(entry.slice(slash + 1)) || prefix > (family === 4 ? 32 : 128)) {
        throw new Error(`LIGHTSPEED_PLATFORM_OAUTH_PRIVATE_NETWORKS has an invalid CIDR range: ${raw.trim()}`);
      }
      addresses.addSubnet(network, prefix, family === 4 ? "ipv4" : "ipv6");
    } else if (isIP(entry)) {
      addresses.addAddress(entry, isIP(entry) === 4 ? "ipv4" : "ipv6");
    } else if (/^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)*\.?$/.test(entry)) {
      hosts.add(entry.replace(/\.$/, ""));
    } else {
      throw new Error(`LIGHTSPEED_PLATFORM_OAUTH_PRIVATE_NETWORKS has an invalid entry: ${raw.trim()}`);
    }
  }
  return { hosts, addresses };
}

export const NO_PRIVATE_NETWORKS: PrivateNetworks = { hosts: new Set(), addresses: new BlockList() };

/// Whether `address` may be reached: a public address, or a private one the
/// operator listed. An IPv6 address that carries an IPv4 address is judged
/// as that IPv4 address.
export function addressAllowed(address: string, allowed: PrivateNetworks): boolean {
  const [ip, type] = addressFamily(address);
  return !PRIVATE_RANGES.check(ip, type) || allowed.addresses.check(ip, type);
}

/// Whether the operator listed `host`: by name, or as an address in a listed range.
function listed(host: string, allowed: PrivateNetworks): boolean {
  if (!isIP(host)) return allowed.hosts.has(host.replace(/\.$/, ""));
  const [ip, type] = addressFamily(host);
  return allowed.addresses.check(ip, type);
}

function addressFamily(address: string): [string, "ipv4" | "ipv6"] {
  const literal = unbracket(address);
  const embedded = embeddedIpv4(literal);
  return embedded ? [embedded, "ipv4"] : [literal, isIP(literal) === 4 ? "ipv4" : "ipv6"];
}

/// A fetch for user-supplied URLs: https only (http only to a listed private
/// host), no redirects, a 10 s limit, and every resolved address checked
/// before connecting, so a public name cannot resolve to a private address.
export function createOutboundFetch(allowed: PrivateNetworks = NO_PRIVATE_NETWORKS): OutboundFetch {
  const dispatcher = new Agent({ connect: { lookup: guardedLookup(allowed) } });
  return async (input, init) => {
    const url = new URL(String(input));
    const host = unbracket(url.hostname.toLowerCase());
    if (url.protocol !== "https:" && !(url.protocol === "http:" && listed(host, allowed))) {
      throw new OutboundRefused(`${url.origin} must use https`);
    }
    if (url.username || url.password) throw new OutboundRefused("URLs with credentials are not fetched");
    // A literal address is connected to without a lookup, so it is checked here.
    if (isIP(host) && !addressAllowed(host, allowed)) {
      throw new OutboundRefused(`${url.host} is a private address`);
    }
    const timeout = AbortSignal.timeout(TIMEOUT_MS);
    return fetch(url, {
      ...init,
      redirect: "error",
      signal: init?.signal ? AbortSignal.any([init.signal, timeout]) : timeout,
      dispatcher,
    } as RequestInit);
  };
}

type LookupCallback = (error: NodeJS.ErrnoException | null, address: string | LookupAddress[], family?: number) => void;

/// The socket lookup: resolve every address and refuse the connection if
/// any is private and not listed, unless the host name itself is listed.
export function guardedLookup(allowed: PrivateNetworks) {
  return (hostname: string, options: { family?: number | string; all?: boolean }, callback: LookupCallback): void => {
    const family = options.family === "IPv4" ? 4 : options.family === "IPv6" ? 6 : Number(options.family ?? 0) as 0 | 4 | 6;
    dnsLookup(hostname, { family, all: true }, (error, addresses) => {
      if (error) return callback(error, []);
      const refused = listed(hostname.toLowerCase(), allowed) ? undefined : addresses.find(entry => !addressAllowed(entry.address, allowed));
      if (refused) {
        return callback(Object.assign(new OutboundRefused(`${hostname} resolves to a private address`), { code: "EPRIVATE" }), []);
      }
      if (options.all) return callback(null, addresses);
      const first = addresses[0];
      if (!first) return callback(Object.assign(new Error(`${hostname} has no address`), { code: "ENOTFOUND" }), []);
      callback(null, first.address, first.family);
    });
  };
}

function unbracket(value: string): string {
  return value.startsWith("[") && value.endsWith("]") ? value.slice(1, -1) : value;
}

/// The IPv4 address an IPv6 address reaches through: IPv4-mapped
/// (`::ffff:0:0/96`), well-known NAT64 (`64:ff9b::/96`) and 6to4
/// (`2002::/16`). A connection to one of these ends at that IPv4 address.
function embeddedIpv4(address: string): string | undefined {
  const words = ipv6Words(address);
  if (!words) return undefined;
  const zeros = (from: number, to: number) => words.slice(from, to).every((word) => word === 0);
  let high: number;
  let low: number;
  if (zeros(0, 5) && words[5] === 0xffff) [high, low] = [words[6]!, words[7]!];
  else if (words[0] === 0x64 && words[1] === 0xff9b && zeros(2, 6)) [high, low] = [words[6]!, words[7]!];
  else if (words[0] === 0x2002) [high, low] = [words[1]!, words[2]!];
  else return undefined;
  return `${high >> 8}.${high & 255}.${low >> 8}.${low & 255}`;
}

/// The eight 16-bit words of an IPv6 address, or undefined for anything else.
function ipv6Words(address: string): number[] | undefined {
  if (isIP(address) !== 6) return undefined;
  let normalized: string;
  try {
    // The URL parser rewrites a dotted IPv4 tail into hex words.
    normalized = new URL(`http://[${address}]/`).hostname.slice(1, -1);
  } catch {
    return undefined;
  }
  const parse = (part: string) => (part ? part.split(":").map((word) => parseInt(word, 16)) : []);
  const [head = "", tail] = normalized.split("::");
  const high = parse(head);
  if (tail === undefined) return high;
  const low = parse(tail);
  return [...high, ...new Array<number>(8 - high.length - low.length).fill(0), ...low];
}
