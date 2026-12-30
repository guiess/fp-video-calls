import { randomUUID } from "node:crypto";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { createRemoteControl } from "../remote-control.js";

const identity = () => ({ version: 2, userId: randomUUID() });
const offer = { type: "offer", sdp: "v=0\r\ns=-\r\n" };
const ice = { type: "ice_candidate", candidate: "candidate:1 1 udp", sdpMid: "", sdpMLineIndex: 0 };
let attach;
beforeEach(() => {
  vi.useFakeTimers();
  attach = createRemoteControl();
});
afterEach(() => vi.useRealTimers());

function socket() {
  const handlers = new Map();
  const packets = [];
  const peer = {
    id: randomUUID(),
    on: (name, handler) => handlers.set(name, handler),
    emit: (name, data) => packets.push([name, data]),
    send: (name, data) => handlers.get(name)(data),
    last: name => packets.findLast(([event]) => event === name)?.[1],
    count: name => packets.filter(([event]) => name === event).length,
  };
  attach(peer);
  return peer;
}

function request() {
  const host = socket(), viewer = socket();
  host.send("rc_register", identity());
  const { code } = host.last("rc_registered");
  viewer.send("rc_connect", { ...identity(), code });
  const { requestId } = host.last("rc_request");
  return { host, viewer, code, requestId };
}

function pair() {
  const session = request();
  session.host.send("rc_decide", { requestId: session.requestId, allow: true });
  return session;
}

it("binds one viewer to a one-time code and awaits the exact host decision", () => {
  const { host, viewer, code, requestId } = request();
  expect(code).toMatch(/^\d{3}-\d{3}-\d{3}$/);
  expect(viewer.last("rc_pending")).toEqual({ requestId });
  viewer.send("rc_decide", { requestId, allow: true });
  host.send("rc_decide", { requestId: randomUUID(), allow: true });
  host.send("rc_decide", { requestId, allow: "false" });
  host.send("rc_signal", { code, signal: offer });
  expect(viewer.count("rc_signal")).toBe(0);
  expect(viewer.count("rc_peer_joined")).toBe(0);
  const other = socket();
  other.send("rc_connect", { ...identity(), code });
  expect(other.count("rc_error")).toBe(1);
  host.send("rc_decide", { requestId, allow: true });
  expect(host.last("rc_peer_joined")).toMatchObject({ requestId });
  expect(viewer.last("rc_peer_joined")).toMatchObject({ requestId });
});

it("relays only opposite peers' role-appropriate bounded signals; never arbitrary targets", () => {
  const { host, viewer, code } = pair();
  const other = pair();
  host.send("rc_signal", { code, signal: offer });
  expect(viewer.last("rc_signal")).toEqual({ signal: offer });
  viewer.send("rc_signal", { code, signal: { ...offer, type: "answer" } });
  viewer.send("rc_signal", { code, signal: ice });
  expect(host.count("rc_signal")).toBe(2);
  socket().send("rc_signal", { code, signal: offer });
  other.host.send("rc_signal", { code, signal: offer });
  host.send("rc_signal", { code, signal: offer, target: other.viewer.id });
  viewer.send("rc_signal", { code, signal: offer });
  for (const signal of [null, {}, { ...offer, sdp: "x".repeat(65537) }, { ...offer, sdp: "v=0\0" },
    { ...ice, candidate: 1 }, { ...ice, sdpMLineIndex: 65536 }, { ...ice, extra: [] }]) {
    host.send("rc_signal", { code, signal });
  }
  expect(host.count("rc_signal")).toBe(2);
  expect(viewer.count("rc_signal")).toBe(1);
  expect(other.viewer.count("rc_signal")).toBe(0);
});

it.each(["deny", "timeout", "viewer", "host", "revoke", "expiry"])("ends both sides on %s", reason => {
  const { host, viewer, code, requestId } = ["deny", "timeout"].includes(reason) ? request() : pair();
  if (reason === "deny") host.send("rc_decide", { requestId, allow: false });
  if (reason === "timeout") vi.advanceTimersByTime(60_001);
  if (reason === "expiry") vi.advanceTimersByTime(3_600_001);
  if (reason === "revoke") host.send("rc_leave", {});
  if (reason === "host") host.send("disconnect");
  if (reason === "viewer") viewer.send("disconnect");
  expect((reason === "host" ? viewer : host).count("rc_peer_left")).toBe(1);
  host.send("rc_decide", { requestId, allow: true });
  host.send("rc_signal", { code, signal: offer });
  expect(viewer.count("rc_signal")).toBe(0);
  const retry = socket();
  retry.send("rc_connect", { ...identity(), code });
  expect(retry.count("rc_error")).toBe(1);
  expect(vi.getTimerCount()).toBe(0);
});

it("expires unused codes, refuses duplicates, self joins and exhausted collisions", () => {
  attach = createRemoteControl({ generateCode: () => "123-456-789" });
  const host = socket(), other = socket();
  host.send("rc_register", identity());
  host.send("rc_register", identity());
  host.send("rc_connect", { ...identity(), code: "123-456-789" });
  other.send("rc_register", identity());
  expect(host.count("rc_error")).toBe(2);
  expect(other.count("rc_error")).toBe(1);
  vi.advanceTimersByTime(300_001);
  expect(host.count("rc_peer_left")).toBe(1);
  expect(vi.getTimerCount()).toBe(0);
});

it("rejects old clients, malformed input and rapid guesses without reflecting secrets", () => {
  const peer = socket();
  for (const data of [null, [], {}, { userId: randomUUID() }, { ...identity(), userId: "x".repeat(1000) }]) {
    peer.send("rc_register", data);
  }
  for (const code of ["", "123-456-789\n", "１２３-456-789", [], null, "123-456-789"]) {
    peer.send("rc_connect", { ...identity(), code });
  }
  expect(peer.count("rc_registered")).toBe(0);
  expect(peer.last("rc_error")).toEqual({ message: "Too many attempts" });
  vi.advanceTimersByTime(60_001);
  peer.send("rc_register", identity());
  expect(peer.count("rc_registered")).toBe(1);
});
