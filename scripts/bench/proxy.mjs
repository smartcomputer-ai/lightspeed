// A TCP proxy that adds distance: everything arrives `delayMs` later, in both directions.
// It limits no bandwidth and loses nothing.
import net from "node:net";
import { once } from "node:events";
import { setTimeout as sleep } from "node:timers/promises";

export async function startProxy(targetPort, delayMs) {
  const sockets = new Set();
  const server = net.createServer((client) => {
    const target = net.connect(targetPort, "127.0.0.1");
    // Opening a connection takes one round trip before the client can send anything.
    const openAt = performance.now() + 2 * delayMs;
    forward(client, target, delayMs, openAt);
    forward(target, client, delayMs, openAt);
    for (const socket of [client, target]) {
      socket.setNoDelay();
      sockets.add(socket);
      socket.on("close", () => sockets.delete(socket));
    }
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return {
    port: server.address().port,
    close: () => { server.close(); for (const socket of sockets) socket.destroy(); },
  };
}

function forward(from, to, delayMs, openAt) {
  // One queue for each direction, because timers alone would not keep the order.
  let queue = Promise.resolve();
  const later = (action) => {
    const at = Math.max(performance.now(), openAt) + delayMs;
    queue = queue.then(async () => {
      const waitMs = at - performance.now();
      if (waitMs > 0) await sleep(waitMs);
      if (!to.destroyed) action();
    });
  };
  from.on("data", (chunk) => later(() => to.write(chunk)));
  from.on("end", () => later(() => to.end()));
  from.on("error", () => to.destroy());
}
