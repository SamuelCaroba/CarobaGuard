"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { test } = require("node:test");

function createUiSandbox(role = "admin") {
  class Element {
    constructor(tag = "div") {
      this.tag = tag;
      this.hidden = false;
      this.disabled = false;
      this.checked = false;
      this.value = "";
      this.textContent = "";
      this.className = "";
      this.dataset = {};
      this.attributes = {};
      this.listeners = {};
      this.children = [];
      this.open = false;
      this.clientWidth = 600;
      this.style = {};
      this.classList = {
        add: () => {},
        remove: () => {},
        toggle: () => {},
        contains: () => true,
      };
    }
    addEventListener(name, listener) { this.listeners[name] = listener; }
    removeEventListener(name, listener) {
      if (this.listeners[name] === listener) delete this.listeners[name];
    }
    setAttribute(name, value) { this.attributes[name] = value; }
    append(...children) { this.children.push(...children); }
    replaceChildren(...children) { this.children = children; }
    focus() {}
    showModal() { this.open = true; }
    close() { this.open = false; }
    getContext() {
      return {
        scale: () => {},
        clearRect: () => {},
        beginPath: () => {},
        moveTo: () => {},
        lineTo: () => {},
        stroke: () => {},
      };
    }
    querySelector() { return new Element(); }
    querySelectorAll() { return []; }
  }

  const elements = {};
  const calls = [];
  const document = {
    getElementById(id) { return elements[id] ||= new Element(); },
    createElement(tag) { return new Element(tag); },
    querySelector() { return null; },
    querySelectorAll() { return []; },
  };
  document.getElementById("ai-setup").querySelectorAll = () => [
    Object.assign(new Element(), { name: "ai-mode", value: "read_only", checked: true }),
  ];

  const fetch = async (url, opts = {}) => {
    calls.push({ url, method: opts.method || "GET", body: opts.body || null });
    const headers = { get: () => "application/json" };
    if (url === "/api/v1/auth/me") {
      return {
        ok: true,
        status: 200,
        headers,
        json: async () => ({ user: { id: "u1", username: "admin", role }, csrf_token: "csrf" }),
      };
    }
    if (url === "/api/v1/metrics/current") {
      return {
        ok: true,
        status: 200,
        headers,
        json: async () => ({
          sampled_at: 1700000000,
          hostname: "host",
          os: "Linux",
          kernel: "6.12",
          architecture: "x86_64",
          uptime_seconds: 100,
          load_average: [0.1, 0.1, 0.1],
          cpu_percent: 5,
          per_core_percent: [5],
          cpu_frequency_mhz: 2000,
          memory: { used_bytes: 100, total_bytes: 1000, percent: 10 },
          swap: { used_bytes: 0, total_bytes: 0, percent: 0 },
          disk: { used_bytes: 100, total_bytes: 1000, percent: 10, read_bytes_per_sec: 0, write_bytes_per_sec: 0 },
          network: { received_bytes_per_sec: 0, transmitted_bytes_per_sec: 0 },
          temperatures: [],
          process_count: 10,
          carobaguard: { cpu_percent: 0.1, memory_bytes: 1024, disk_bytes: 1024, network_bytes_per_sec: 0, db_writes_per_minute: 1 },
          telemetry_interval_seconds: 15,
          performance_mode: false,
        }),
      };
    }
    if (url === "/api/v1/doctor") {
      return {
        ok: true,
        status: 200,
        headers,
        json: async () => ({
          checked_at: 1700000000,
          overall: "warning",
          issues: 1,
          findings: [{
            category: "cpu",
            severity: "warning",
            title: "CPU",
            details: "85.0%; elevated.",
            confidence: 1.0,
            evidence: {},
            causes: ["Processo em loop"],
            recommendations: ["Inspecionar htop"],
            impact: "Latência elevada",
            suggested_action: "Inspecionar processos",
          }],
        }),
      };
    }
    return {
      ok: true,
      status: 200,
      headers,
      json: async () => [],
    };
  };

  const sandbox = {
    window: {
      addEventListener: () => {},
      confirm: () => false,
      devicePixelRatio: 1,
      localStorage: { getItem: () => null, setItem: () => {} },
    },
    localStorage: { getItem: () => null, setItem: () => {} },
    document,
    navigator: { clipboard: { writeText: async () => {} } },
    EventSource: class { addEventListener() {} close() {} },
    URLSearchParams,
    Headers,
    Date,
    Math,
    Promise,
    JSON,
    setTimeout,
    clearTimeout,
    fetch,
  };

  const context = vm.createContext(sandbox);
  const recoveryCode = fs.readFileSync(path.join(__dirname, "../web/chat-recovery.js"), "utf8");
  const appCode = fs.readFileSync(path.join(__dirname, "../web/app.js"), "utf8");
  vm.runInContext(recoveryCode, context);
  vm.runInContext(appCode, context);
  vm.runInContext(`state.user = { id: "u1", username: "admin", role: ${JSON.stringify(role)} }; state.csrf = "csrf";`, context);
  return { context, document, elements, calls };
}

test("loadAudit sends active filter parameters to backend", async () => {
  const { context, document, calls } = createUiSandbox("admin");
  document.getElementById("audit-origin").value = "ai";
  document.getElementById("audit-result").value = "failure";
  document.getElementById("audit-actor").value = "opencode";
  document.getElementById("audit-action").value = "bash";

  await vm.runInContext("loadAudit()", context);
  const auditCall = calls.find((c) => c.url.startsWith("/api/v1/audit"));
  assert.ok(auditCall);
  assert.match(auditCall.url, /origin=ai/);
  assert.match(auditCall.url, /result=failure/);
  assert.match(auditCall.url, /actor=opencode/);
  assert.match(auditCall.url, /action=bash/);
});

test("loadAdmin gates admin-only panels by role", async () => {
  const op = createUiSandbox("operator");
  await vm.runInContext("loadAdmin()", op.context);
  assert.equal(op.elements["users-panel"].hidden, true);
  assert.equal(op.elements["backups-panel"].hidden, true);
  assert.equal(op.calls.some((c) => c.url === "/api/v1/users"), false);

  const adm = createUiSandbox("admin");
  await vm.runInContext("loadAdmin()", adm.context);
  assert.equal(adm.elements["users-panel"].hidden, false);
  assert.equal(adm.elements["backups-panel"].hidden, false);
  assert.equal(adm.calls.some((c) => c.url === "/api/v1/users"), true);
  assert.equal(adm.calls.some((c) => c.url === "/api/v1/backups"), true);
});

test("mutateContainer requires confirm-dialog approval before stopping", async () => {
  const { context, document, elements, calls } = createUiSandbox("operator");
  document.getElementById("confirm-dialog");
  const pending = vm.runInContext('mutateContainer("abcdef123456", "stop")', context);
  assert.equal(elements["confirm-dialog"].open, true);
  assert.equal(calls.some((c) => c.url.includes("/actions")), false);
  elements["confirm-accept"].listeners.click();
  await pending;
  assert.equal(calls.some((c) => c.url === "/api/v1/docker/containers/abcdef123456/actions" && c.method === "POST"), true);
});

test("loadDoctor renders causes, impact and recommendations", async () => {
  const { context, elements } = createUiSandbox("viewer");
  await vm.runInContext("loadDoctor()", context);
  const card = elements["doctor-findings"].children[0];
  const hints = card.children.find((child) => child.className === "finding-hints");
  assert.ok(hints);
  assert.equal(hints.children.length, 3);
});
