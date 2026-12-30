import { randomInt, randomUUID } from "node:crypto";
import { isPlainObject } from "./telemetry-validation.js";

const MINUTE = 60_000;
const CODE_LIFETIME = 5 * MINUTE;
const SESSION_LIFETIME = 60 * MINUTE;
const HEARTBEAT = 10_000;
const MAX_SESSIONS = 1_000;
const MAX_CODE_ATTEMPTS = 8;
const MAX_SDP = 65_536;
const MAX_CANDIDATE = 2_048;
const MAX_MID = 64;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
const CODE = /^\d{3}-\d{3}-\d{3}$/;

function newCode() {
  return randomInt(1_000_000_000).toString().padStart(9, "0").match(/.../g).join("-");
}

function budget(limit, now) {
  let remaining = 0, reset = 0;
  return () => {
    const time = now();
    if (time >= reset) {
      remaining = limit;
      reset = time + MINUTE;
    }
    if (!remaining) return false;
    remaining--;
    return true;
  };
}

function exact(value, keys) {
  return isPlainObject(value) && Object.keys(value).length === keys.length &&
    keys.every(key => Object.hasOwn(value, key));
}

function isIdentity(data, keys) {
  return exact(data, keys) && data.version === 2 &&
    typeof data.userId === "string" && UUID.test(data.userId);
}

function isCandidate(signal) {
  const { candidate, sdpMid, sdpMLineIndex } = signal;
  return exact(signal, ["type", "candidate", "sdpMid", "sdpMLineIndex"]) &&
    typeof candidate === "string" && candidate.length <= MAX_CANDIDATE &&
    /^candidate:[\x20-\x7e]+$/.test(candidate) &&
    (sdpMid === null || (typeof sdpMid === "string" && sdpMid.length <= MAX_MID && /^[\w.-]*$/.test(sdpMid))) &&
    (sdpMLineIndex === null || (Number.isInteger(sdpMLineIndex) && sdpMLineIndex >= 0 && sdpMLineIndex <= 65535));
}

function isSignal(signal, isHost) {
  if (!isPlainObject(signal)) return false;
  if (signal.type === "ice_candidate") return isCandidate(signal);
  return exact(signal, ["type", "sdp"]) && signal.type === (isHost ? "offer" : "answer") &&
    typeof signal.sdp === "string" && signal.sdp.length <= MAX_SDP &&
    /^v=0\r?\n[\x20-\x7e\r\n]+$/.test(signal.sdp);
}

function reject(socket, message = "Pairing unavailable") {
  socket.emit("rc_error", { message });
}

/** Create one process-local pairing registry. Socket references, not UUID labels, authorize delivery. */
export function createRemoteControl({ generateCode = newCode, now = Date.now } = {}) {
  const sessions = new Map();
  const membership = new Map();
  const canAttempt = budget(3_000, now);

  function finish(session) {
    if (!session || sessions.get(session.code) !== session) return;
    clearTimeout(session.timeout);
    clearInterval(session.heartbeat);
    sessions.delete(session.code);
    for (const peer of [session.host, session.viewer]) {
      if (!peer) continue;
      membership.delete(peer);
      peer.emit("rc_peer_left", {});
    }
  }

  function expireAfter(session, lifetime) {
    clearTimeout(session.timeout);
    session.expires = now() + lifetime;
    session.timeout = setTimeout(() => finish(session), lifetime);
  }

  function current(session) {
    if (session && now() >= session.expires) finish(session);
    else return session;
  }

  function register(host, data) {
    if (!isIdentity(data, ["version", "userId"]) || sessions.size >= MAX_SESSIONS) return reject(host);
    for (let attempt = 0; attempt < MAX_CODE_ATTEMPTS; attempt++) {
      const code = generateCode();
      if (sessions.has(code)) continue;
      const session = { code, host, hostId: data.userId };
      sessions.set(code, session);
      membership.set(host, session);
      expireAfter(session, CODE_LIFETIME);
      return host.emit("rc_registered", { code });
    }
    reject(host);
  }

  function connect(viewer, data) {
    if (!isIdentity(data, ["version", "userId", "code"]) ||
        typeof data.code !== "string" || !CODE.test(data.code)) return reject(viewer);
    const session = current(sessions.get(data.code));
    if (!session || session.viewer) return reject(viewer);
    const requestId = randomUUID();
    Object.assign(session, { viewer, viewerId: data.userId, requestId });
    membership.set(viewer, session);
    expireAfter(session, MINUTE);
    viewer.emit("rc_pending", { requestId });
    session.host.emit("rc_request", { requestId });
  }

  function decide(host, data) {
    const session = current(membership.get(host));
    if (!session?.viewer || session.host !== host || session.isActive ||
        !exact(data, ["requestId", "allow"]) || data.requestId !== session.requestId ||
        typeof data.allow !== "boolean") return reject(host);
    if (!data.allow) return finish(session);
    session.isActive = true;
    expireAfter(session, SESSION_LIFETIME);
    const { viewer, requestId } = session;
    viewer.emit("rc_peer_joined", { requestId, userId: session.hostId });
    host.emit("rc_peer_joined", { requestId, userId: session.viewerId });
    session.heartbeat = setInterval(() => {
      if (!current(session)) return;
      for (const peer of [host, viewer]) peer.emit("rc_alive", {});
    }, HEARTBEAT);
  }

  function relay(socket, data) {
    const session = current(membership.get(socket));
    if (!session?.isActive || !exact(data, ["code", "signal"]) ||
        data.code !== session.code) return reject(socket);
    const isHost = session.host === socket;
    if (!isSignal(data.signal, isHost)) return reject(socket);
    const peer = isHost ? session.viewer : session.host;
    peer.emit("rc_signal", { signal: data.signal });
  }

  return socket => {
    const canPair = budget(10, now);
    const canSignal = budget(240, now);
    for (const [event, handler] of [["rc_register", register], ["rc_connect", connect]]) {
      socket.on(event, data => {
        if (!canPair() || !canAttempt()) return reject(socket, "Too many attempts");
        if (membership.has(socket)) return reject(socket);
        handler(socket, data);
      });
    }
    socket.on("rc_decide", data => decide(socket, data));
    socket.on("rc_signal", data => canSignal() ? relay(socket, data) : reject(socket));
    socket.on("rc_leave", data => exact(data, []) ? finish(membership.get(socket)) : reject(socket));
    socket.on("disconnect", () => finish(membership.get(socket)));
  };
}
