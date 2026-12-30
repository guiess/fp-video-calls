import { once } from "node:events";
import fs from "node:fs";
import { io } from "socket.io-client";
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest";

const state = vi.hoisted(() => ({ verifyIdToken: vi.fn(), io: null, server: null }));

vi.mock("firebase-admin", () => ({
  default: {
    credential: { cert: vi.fn() },
    initializeApp: vi.fn(),
    auth: () => ({ verifyIdToken: state.verifyIdToken }),
  },
}));
vi.mock("../chat-db.js", () => ({
  default: { prepare: () => ({ get: () => undefined, run: vi.fn(), all: () => [] }) },
}));
vi.mock("../chat-routes.js", async () => {
  const { Router } = await import("express");
  return { default: Router(), serveLocalAttachment: (_req, res) => res.sendStatus(403) };
});
vi.mock("socket.io", async (importOriginal) => {
  const original = await importOriginal();
  return {
    ...original,
    Server: class extends original.Server {
      constructor(server, options) {
        super(server, options);
        state.io = this;
        state.server = server;
      }
    },
  };
});

const clients = [];
let failureListeners;

async function connect() {
  const port = state.server.address().port;
  const transport = io(`http://127.0.0.1:${port}`, {
    transports: ["websocket"],
    reconnection: false,
    forceNew: true,
  });
  const packets = [];
  transport.onAny((event, payload) => packets.push([event, payload]));
  clients.push(transport);
  await once(transport, "connect");
  return {
    transport,
    packets,
    socket: state.io.sockets.sockets.get(transport.id),
    send: (event, payload) => transport.emit(event, payload),
    hasEvent: (event) => packets.some(([name]) => name === event),
    async expectError(code) {
      await vi.waitFor(() => expect(packets).toContainEqual(["error", { code }]));
    },
  };
}

beforeAll(async () => {
  failureListeners = {
    uncaughtException: process.listeners("uncaughtException"),
    unhandledRejection: process.listeners("unhandledRejection"),
  };
  vi.stubEnv("PORT", "0");
  vi.stubEnv("HOST", "127.0.0.1");
  vi.stubEnv("FIREBASE_SERVICE_ACCOUNT_JSON", Buffer.from("{}").toString("base64"));
  vi.stubEnv("CORS_ORIGINS", "http://localhost");
  const existsSync = fs.existsSync;
  const certificates = vi.spyOn(fs, "existsSync").mockImplementation((file) =>
    /dev\.(key|crt)$/.test(String(file)) ? false : existsSync(file));
  await import("../index.js");
  certificates.mockRestore();
  if (!state.server.listening) await once(state.server, "listening");
});

afterEach(async () => {
  for (const transport of clients.splice(0)) transport.close();
  await vi.waitFor(() => expect(state.io.sockets.sockets.size).toBe(0));
  state.verifyIdToken.mockReset();
});

afterAll(async () => {
  if (state.io) await new Promise((resolve) => state.io.close(resolve));
  for (const [event, original] of Object.entries(failureListeners || {})) {
    for (const listener of process.listeners(event)) {
      if (!original.includes(listener)) process.removeListener(event, listener);
    }
  }
  vi.unstubAllEnvs();
});

async function telemetryPair() {
  const alice = await connect();
  const bob = await connect();
  const roomId = `telemetry-${alice.socket.id}`;
  for (const [client, userId] of [[alice, "alice"], [bob, "bob"]]) {
    client.send("join_room", { roomId, userId, displayName: userId });
    await vi.waitFor(() => expect(client.hasEvent("room_joined")).toBe(true));
  }
  await consentBarrier(bob, roomId, "bob");
  return { alice, bob, roomId };
}

async function consentBarrier(client, roomId, userId = "alice") {
  const before = client.packets.filter(([event]) => event === "room_joined").length;
  client.send("telemetry_subscribe", { roomId });
  client.send("join_room", { roomId, userId, displayName: userId });
  await vi.waitFor(() => expect(client.packets.filter(([event]) => event === "room_joined").length).toBeGreaterThan(before));
}

describe("integrated telemetry amendment over actual Socket.IO", () => {
  it("preserves text-v2/metrics and blocks publishers without consent", async () => {
    const { alice, bob, roomId } = await telemetryPair();
    const metrics = { roomId, peerId: "bob", ts: Date.now(), metrics: { rttMs: 1 } };
    alice.send("telemetry_data", metrics);
    await vi.waitFor(() => expect(alice.packets).toContainEqual(["telemetry_error", { code: "TELEMETRY_FORBIDDEN" }]));
    await consentBarrier(alice, roomId);
    alice.send("telemetry_data", metrics);
    alice.send("telemetry_data", { roomId, peerId: "bob", ts: Date.now(), version: 2, text: "line 1\n\u2603" });
    await vi.waitFor(() => expect(bob.packets.filter(([event]) => event === "telemetry_data")).toHaveLength(2));
    expect(bob.packets.find(([event, sample]) => event === "telemetry_data" && sample.version === 2)?.[1])
      .toMatchObject({ senderId: "alice", senderName: "alice", text: "line 1\n\u2603", roomId });
  });

  it("rejects unsupported versions and malformed payloads with explicit standard errors", async () => {
    const { alice, roomId } = await telemetryPair();
    await consentBarrier(alice, roomId);
    alice.send("telemetry_data", { roomId, peerId: "bob", ts: Date.now(), version: 3, text: "synthetic" });
    await vi.waitFor(() => expect(alice.packets).toContainEqual(["telemetry_error", { code: "TELEMETRY_UNSUPPORTED_VERSION" }]));
    alice.send("telemetry_data", null);
    await vi.waitFor(() => expect(alice.packets).toContainEqual(["telemetry_error", { code: "TELEMETRY_INVALID" }]));
  });

  it.each(["unsubscribe", "leave", "close"])("keeps quota across actual %s/rejoin events", async transition => {
    const { alice, bob, roomId } = await telemetryPair();
    await consentBarrier(alice, roomId);
    const startedAt = Date.now();
    for (let index = 0; index < 20; index++) {
      alice.send("telemetry_data", { roomId, peerId: "bob", ts: Date.now(), metrics: { rttMs: 1 } });
    }
    await vi.waitFor(() => expect(bob.packets.filter(([event]) => event === "telemetry_data")).toHaveLength(20));
    if (transition === "unsubscribe") alice.send("telemetry_unsubscribe", { roomId });
    if (transition === "leave") alice.send("leave_room", { roomId, userId: "alice" });
    if (transition === "close") {
      await alice.transport.timeout(5000).emitWithAck("close_room", { roomId });
      bob.send("join_room", { roomId, userId: "bob", displayName: "bob" });
      bob.send("telemetry_subscribe", { roomId });
    }
    alice.send("join_room", { roomId, userId: "alice", displayName: "alice" });
    await consentBarrier(alice, roomId);
    expect(Date.now() - startedAt).toBeLessThan(5000);
    alice.send("telemetry_data", { roomId, peerId: "bob", ts: Date.now(), metrics: { rttMs: 1 } });
    await vi.waitFor(() => expect(alice.packets).toContainEqual(["telemetry_error", { code: "TELEMETRY_RATE_LIMITED" }]));
    expect(bob.packets.filter(([event]) => event === "telemetry_data")).toHaveLength(20);
  });

  it("replacement revokes old telemetry delivery and requires fresh consent from the new socket", async () => {
    const { alice, bob, roomId } = await telemetryPair();
    await consentBarrier(alice, roomId);
    const replacement = await connect();
    replacement.send("join_room", { roomId, userId: "alice", displayName: "alice" });
    await vi.waitFor(() => expect(replacement.hasEvent("room_joined")).toBe(true));
    const payload = { roomId, peerId: "bob", ts: Date.now(), version: 2, text: "synthetic" };
    alice.send("telemetry_data", payload);
    replacement.send("telemetry_data", payload);
    for (const client of [alice, replacement]) {
      await vi.waitFor(() => expect(client.packets).toContainEqual(["telemetry_error", { code: "TELEMETRY_FORBIDDEN" }]));
    }
    await consentBarrier(replacement, roomId);
    replacement.send("telemetry_data", payload);
    await vi.waitFor(() => expect(bob.hasEvent("telemetry_data")).toBe(true));
    expect(alice.socket.rooms.has(`room:${roomId}`)).toBe(false);
  });
});

describe("index.js private authentication wiring over Socket.IO", () => {
  it("pairs RC sockets without granting private chat access", async () => {
    const host = await connect(), viewer = await connect();
    host.send("rc_register", { version: 2, userId: crypto.randomUUID() });
    await vi.waitFor(() => expect(host.hasEvent("rc_registered")).toBe(true));
    const { code } = host.packets.find(([name]) => name === "rc_registered")[1];
    viewer.send("rc_connect", { version: 2, userId: crypto.randomUUID(), code });
    await vi.waitFor(() => expect(host.hasEvent("rc_request")).toBe(true));
    const { requestId } = host.packets.find(([name]) => name === "rc_request")[1];
    host.send("rc_decide", { requestId, allow: true });
    await vi.waitFor(() => expect(viewer.hasEvent("rc_peer_joined")).toBe(true));
    expect(viewer.socket._chatUid).toBeUndefined();
    expect(host.socket._chatUid).toBeUndefined();
    expect(state.verifyIdToken).not.toHaveBeenCalled();
    viewer.transport.close();
    await vi.waitFor(() => expect(host.hasEvent("rc_peer_left")).toBe(true));
  });

  it("allows guest connection and ordinary room join without Firebase login", async () => {
    const client = await connect();
    client.send("join_room", { roomId: "auth-test-guest", userId: "guest", displayName: "Guest" });
    await vi.waitFor(() => expect(client.hasEvent("room_joined")).toBe(true));
    expect(client.socket._chatUid).toBeUndefined();
    expect(state.verifyIdToken).not.toHaveBeenCalled();
  });

  it("uses the actual Firebase verifier and delivers private events only to the token identity", async () => {
    state.verifyIdToken.mockResolvedValue({ uid: "verified-user" });
    const client = await connect();
    client.send("chat_auth", { uid: "victim", token: "valid-token" });
    await vi.waitFor(() => expect(client.socket._chatUid).toBe("verified-user"));
    expect(state.verifyIdToken).toHaveBeenCalledWith("valid-token");
    expect(client.socket.rooms.has("user:victim")).toBe(false);
    state.io.to("user:verified-user").emit("private-test", {});
    await vi.waitFor(() => expect(client.hasEvent("private-test")).toBe(true));
  });

  it("retains guest membership but stops private delivery after rejected reauthentication", async () => {
    state.verifyIdToken.mockResolvedValueOnce({ uid: "verified-user" });
    const client = await connect();
    client.send("join_room", { roomId: "auth-test-call", userId: "guest", displayName: "Guest" });
    await vi.waitFor(() => expect(client.hasEvent("room_joined")).toBe(true));
    client.send("chat_auth", { token: "valid-token" });
    await vi.waitFor(() => expect(client.socket._chatUid).toBe("verified-user"));
    client.send("chat_auth", {});
    await client.expectError("AUTH_REQUIRED");
    state.io.to("user:verified-user").emit("private-after-rejection", {});
    state.io.to(client.socket.id).emit("delivery-barrier", {});
    await vi.waitFor(() => expect(client.hasEvent("delivery-barrier")).toBe(true));
    expect(client.hasEvent("private-after-rejection")).toBe(false);
    expect(client.transport.connected).toBe(true);
    expect(client.socket.rooms.size).toBe(2);
  });

  it("requires a fresh auth event on reconnection rather than inheriting private membership", async () => {
    state.verifyIdToken.mockResolvedValue({ uid: "verified-user" });
    const client = await connect();
    client.send("chat_auth", { token: "first-token" });
    await vi.waitFor(() => expect(client.socket._chatUid).toBe("verified-user"));
    client.transport.disconnect();
    await vi.waitFor(() => expect(state.io.sockets.sockets.size).toBe(0));
    const reconnected = once(client.transport, "connect");
    client.transport.connect();
    await reconnected;
    const socket = state.io.sockets.sockets.get(client.transport.id);
    expect(socket._chatUid).toBeUndefined();
    expect(socket.rooms.has("user:verified-user")).toBe(false);
    client.send("chat_auth", { token: "fresh-token" });
    await vi.waitFor(() => expect(socket._chatUid).toBe("verified-user"));
    expect(state.verifyIdToken).toHaveBeenLastCalledWith("fresh-token");
  });

  it.each(["user:verified-user", "room:private-test"])(
    "prevents a guest from subscribing to reserved private/internal channels through room ID %s",
    async (roomId) => {
      state.verifyIdToken.mockResolvedValue({ uid: "verified-user" });
      const owner = await connect();
      const guest = await connect();
      owner.send("chat_auth", { token: "valid-token" });
      await vi.waitFor(() => expect(owner.socket._chatUid).toBe("verified-user"));
      guest.send("join_room", { roomId, userId: "guest", displayName: "Guest" });
      await guest.expectError("BAD_REQUEST");
      state.io.to("user:verified-user").emit("private-namespace-probe", {});
      state.io.to(guest.socket.id).emit("guest-delivery-barrier", {});
      await vi.waitFor(() => expect(owner.hasEvent("private-namespace-probe")).toBe(true));
      await vi.waitFor(() => expect(guest.hasEvent("guest-delivery-barrier")).toBe(true));
      expect(guest.hasEvent("private-namespace-probe")).toBe(false);
      expect(guest.socket.rooms.size).toBe(1);
      expect(guest.socket._chatUid).toBeUndefined();
    },
  );

  it("isolates a guest room whose wire ID equals another socket's automatic channel", async () => {
    const owner = await connect();
    const guest = await connect();
    const roomId = owner.socket.id;
    guest.send("join_room", { roomId, userId: "guest", displayName: "Guest" });
    await vi.waitFor(() => expect(guest.hasEvent("room_joined")).toBe(true));
    expect(guest.socket.rooms.has(`room:${roomId}`)).toBe(true);
    expect(guest.socket.rooms.has(roomId)).toBe(false);
    state.io.to(owner.socket.id).emit("socket-channel-probe", {});
    state.io.to(guest.socket.id).emit("guest-delivery-barrier", {});
    await vi.waitFor(() => expect(owner.hasEvent("socket-channel-probe")).toBe(true));
    await vi.waitFor(() => expect(guest.hasEvent("guest-delivery-barrier")).toBe(true));
    expect(guest.hasEvent("socket-channel-probe")).toBe(false);
  });

  it.each([null, {}, { uid: "victim" }, { token: "invalid-token" }])(
    "revokes previous private identity even for payloads rejected by the old global guard: %j",
    async (payload) => {
      state.verifyIdToken.mockResolvedValueOnce({ uid: "verified-user" });
      state.verifyIdToken.mockRejectedValueOnce(new TypeError("invalid"));
      const client = await connect();
      client.send("chat_auth", { token: "valid-token" });
      await vi.waitFor(() => expect(client.socket._chatUid).toBe("verified-user"));
      client.send("chat_auth", payload);
      await client.expectError(payload?.token ? "AUTH_FAILED" : "AUTH_REQUIRED");
      expect(client.socket._chatUid).toBeUndefined();
      expect(client.socket.rooms.has("user:verified-user")).toBe(false);
    },
  );
});
