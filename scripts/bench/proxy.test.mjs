import assert from "node:assert/strict";
import net from "node:net";
import { once } from "node:events";
import test from "node:test";
import { startProxy } from "./proxy.mjs";

test("everything arrives in order, one distance later in each direction", async (t) => {
  const echo = net.createServer((socket) => socket.pipe(socket)).listen(0, "127.0.0.1");
  await once(echo, "listening");
  t.after(() => echo.close());
  const proxy = await startProxy(echo.address().port, 20);
  t.after(proxy.close);
  const socket = net.connect(proxy.port, "127.0.0.1");
  socket.setEncoding("utf8");

  const roundTrip = async (text) => {
    const startedAt = performance.now();
    let received = "";
    socket.write(text);
    while (received.length < text.length) received += (await once(socket, "data"))[0];
    assert.equal(received, text);
    return performance.now() - startedAt;
  };
  // The first one also waits until the connection is open. Timers may be 1 ms early.
  assert.ok(await roundTrip("hello") >= 78);
  assert.ok(await roundTrip("again") >= 38);
  await roundTrip(Array.from({ length: 50_000 }, (_, index) => index).join());

  socket.end();
  await once(socket, "close");
});
