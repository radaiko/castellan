/* Behavioral tests for the sandboxed dashboard runtime (run: node --test core-rs/web/dashboard-runtime.test.js). */
"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const CHANNEL = "0123456789abcdef0123456789abcdef";
const runtimeSource = fs.readFileSync(path.join(__dirname, "dashboard-runtime.js"), "utf8");

function makeElement(tag, attrs, text) {
  const attributes = Object.assign({}, attrs || {});
  const node = {
    nodeType: 1,
    tagName: tag.toUpperCase(),
    _textContent: text || "",
    disabled: false,
    parentNode: null,
    children: [],
    style: {},
    get textContent() {
      return this._textContent;
    },
    set textContent(value) {
      this._textContent = value;
      if (value === "") this.children = [];
    },
    appendChild(child) {
      child.parentNode = this;
      this.children.push(child);
      return child;
    },
    addEventListener(type, fn) {
      if (!this.listeners) this.listeners = {};
      if (!this.listeners[type]) this.listeners[type] = [];
      this.listeners[type].push(fn);
    },
    click() {
      for (const fn of (this.listeners && this.listeners.click) || []) {
        fn({ target: this, preventDefault() {} });
      }
    },
    hasAttribute(name) {
      return Object.prototype.hasOwnProperty.call(attributes, name);
    },
    getAttribute(name) {
      return this.hasAttribute(name) ? attributes[name] : null;
    },
    setAttribute(name, value) {
      attributes[name] = String(value);
    },
    removeAttribute(name) {
      delete attributes[name];
    }
  };
  return node;
}

function makePort(peer) {
  return {
    peer: peer || null,
    onmessage: null,
    started: false,
    closed: false,
    postMessage(data) {
      if (this.peer && typeof this.peer.onmessage === "function") {
        this.peer.onmessage({ data });
      }
    },
    start() {
      this.started = true;
    },
    close() {
      this.closed = true;
    }
  };
}

function createRuntime(entities, extraNodes, lists) {
  const extra = extraNodes || [];
  const textNode = makeElement("span", {
    "data-castellan-entity": "sensor.temp",
    "data-castellan-field": "state"
  }, "loading");
  const buttonNode = makeElement("button", {
    "data-castellan-entity": "light.hallway",
    "data-castellan-action": "toggle"
  }, "Toggle");
  const siteButtonNode = makeElement("button", {
    "data-castellan-entity": "site2:light.hallway",
    "data-castellan-action": "toggle"
  }, "Site Toggle");
  siteButtonNode.disabled = true;
  const viewerButton = makeElement("button", {
    "data-castellan-entity": "sensor.temp",
    "data-castellan-action": "toggle"
  }, "Viewer");
  buttonNode.disabled = true;
  viewerButton.disabled = true;
  const messageNode = makeElement("p", { "data-castellan-message-for": "light.hallway" }, "");

  const listeners = { click: [], message: [], DOMContentLoaded: [] };
  const docListeners = { click: [], message: [], DOMContentLoaded: [] };
  const sent = [];
  const actions = [];
  const parent = {
    postMessage(data, targetOrigin, transfer) {
      sent.push({ data, targetOrigin, transfer: transfer || [] });
    }
  };
  let counter = 0;

  const document = {
    readyState: "complete",
    hidden: false,
    createElement(tag) {
      return makeElement(tag, {}, "");
    },
    createElementNS(_namespace, tag) {
      return makeElement(tag, {}, "");
    },
    addEventListener(type, fn) {
      if (!docListeners[type]) docListeners[type] = [];
      docListeners[type].push(fn);
    },
    querySelectorAll(selector) {
      if (selector === "[data-castellan-entity]") return [textNode, buttonNode, siteButtonNode, viewerButton].concat(extra);
      if (selector === "[data-castellan-message-for]") return [messageNode];
      if (selector === "[data-castellan-widget]") return extra.filter((node) => node.hasAttribute("data-castellan-widget"));
      if (selector === '[data-castellan-widget="list"]') return extra.filter((node) => node.getAttribute("data-castellan-widget") === "list");
      return [];
    }
  };

  const window = {
    __CASTELLAN_LIVE__: { entities: entities || {}, lists: lists || {} },
    location: { hash: "#castellan-channel=" + CHANNEL },
    parent,
    crypto: {
      getRandomValues(bytes) {
        for (let i = 0; i < bytes.length; i += 1) {
          counter += 1;
          bytes[i] = counter & 0xff;
        }
        return bytes;
      }
    },
    addEventListener(type, fn) {
      if (!listeners[type]) listeners[type] = [];
      listeners[type].push(fn);
    }
  };

  let lastChannel = null;
  class MessageChannel {
    constructor() {
      this.port1 = makePort();
      this.port2 = makePort();
      this.port1.peer = this.port2;
      this.port2.peer = this.port1;
      lastChannel = this;
    }
  }

  const intervals = [];
  const context = vm.createContext({
    window,
    document,
    Uint8Array,
    MessageChannel,
    setInterval(fn) {
      intervals.push(fn);
      return intervals.length;
    }
  });
  vm.runInContext(runtimeSource, context);

  const hello = sent.find((item) => item.data && item.data.type === "castellan:hello");
  assert.ok(hello, "runtime must send a hello handshake");
  assert.equal(hello.targetOrigin, "*", "hello only targets the parent window");
  assert.equal(hello.data.channel, CHANNEL);
  assert.equal(hello.transfer.length, 1, "hello must transfer exactly one MessagePort");
  const parentPort = hello.transfer[0];
  parentPort.onmessage = function (event) {
    actions.push(event.data);
  };
  parentPort.start();

  return {
    textNode,
    buttonNode,
    siteButtonNode,
    viewerButton,
    extraNodes: extra,
    messageNode,
    sent,
    actions,
    hello,
    intervals,
    parentPort,
    framePort: lastChannel.port2,
    doc: document,
    win: window,
    parent,
    listeners,
    docListeners,
    click(node) {
      let prevented = false;
      const event = {
        target: node,
        preventDefault() {
          prevented = true;
        }
      };
      for (const fn of docListeners.click) fn(event);
      return prevented;
    },
    // Parent -> runtime traffic goes over the transferred port only.
    sendUpdate(data) {
      parentPort.postMessage(data);
    },
    sendResult(data) {
      parentPort.postMessage(data);
    },
    // Simulate a compromised document trying window.postMessage at the runtime:
    // the runtime has no window message listener at all.
    windowMessage(source, data) {
      for (const fn of listeners.message) fn({ source, data });
    }
  };
}

test("runtime handshakes with a secret channel and dedicated MessagePort only", () => {
  const env = createRuntime({});
  assert.equal(env.sent.length, 1, "only the hello message uses window postMessage");
  assert.equal(env.listeners.message.length, 0, "runtime must not trust window messages");
  assert.equal(env.docListeners.message.length, 0);
  env.windowMessage(env.win.parent, {
    type: "castellan:update",
    channel: CHANNEL,
    entities: { "sensor.temp": { state: "forged" } }
  });
  assert.notEqual(env.textNode.textContent, "forged");
});

test("runtime does not connect when MessageChannel is unavailable", () => {
  // Evaluate the runtime in a context without MessageChannel; it must fail
  // closed (no window-level fallback, actions disabled).
  const textNode = makeElement("span", {
    "data-castellan-entity": "sensor.temp",
    "data-castellan-field": "state"
  }, "loading");
  const buttonNode = makeElement("button", {
    "data-castellan-entity": "light.hallway",
    "data-castellan-action": "toggle"
  }, "Toggle");
  const sent = [];
  const listeners = { click: [], message: [] };
  const document = {
    readyState: "complete",
    addEventListener(type, fn) {
      if (!listeners[type]) listeners[type] = [];
      listeners[type].push(fn);
    },
    querySelectorAll(selector) {
      if (selector === "[data-castellan-entity]") return [textNode, buttonNode];
      if (selector === "[data-castellan-message-for]") return [];
      return [];
    }
  };
  const window = {
    __CASTELLAN_LIVE__: {
      entities: {
        "sensor.temp": { state: "21", can_control: false, attributes: {} },
        "light.hallway": { state: "on", can_control: true, attributes: {} }
      }
    },
    location: { hash: "#castellan-channel=" + CHANNEL },
    parent: {
      postMessage(data) {
        sent.push(data);
      }
    },
    addEventListener(type, fn) {
      if (!listeners[type]) listeners[type] = [];
      listeners[type].push(fn);
    }
  };
  const context = vm.createContext({ window, document, Uint8Array });
  vm.runInContext(runtimeSource, context);
  assert.equal(sent.length, 0, "no insecure fallback handshake");
  assert.equal(textNode.textContent, "21");
  assert.equal(buttonNode.disabled, false);
  for (const fn of listeners.click) {
    fn({ target: buttonNode, preventDefault() {} });
  }
  assert.equal(buttonNode.getAttribute("aria-busy"), null);
});

test("renders initial snapshot, enforces can_control and accepts port updates", () => {
  const env = createRuntime({
    "sensor.temp": { state: "21.5", can_control: false, attributes: {} },
    "light.hallway": { state: "on", can_control: true, attributes: { brightness: 180 } }
  });
  assert.equal(env.textNode.textContent, "21.5");
  assert.equal(env.buttonNode.disabled, false);
  assert.equal(env.viewerButton.disabled, true);
  assert.equal(env.textNode.getAttribute("aria-disabled"), null);
  assert.equal(env.viewerButton.getAttribute("aria-disabled"), "true");

  env.sendUpdate({
    type: "castellan:update",
    entities: {
      "sensor.temp": { state: "22.0", can_control: false, attributes: {} },
      "light.hallway": { state: "off", can_control: true, attributes: {} }
    }
  });
  assert.equal(env.textNode.textContent, "22.0");

  // A malformed payload over the trusted port is ignored.
  env.sendUpdate({ type: "castellan:update", entities: [] });
  assert.equal(env.textNode.textContent, "22.0");
});

test("click sends action over the MessagePort and waits for read-back result", () => {
  const env = createRuntime({
    "sensor.temp": { state: "21.5", can_control: false, attributes: {} },
    "light.hallway": { state: "on", can_control: true, attributes: {} }
  });

  const prevented = env.click(env.buttonNode);
  assert.equal(prevented, true);
  assert.equal(env.actions.length, 1);
  const out = env.actions[0];
  assert.equal(out.type, "castellan:action");
  assert.equal(out.entity_id, "light.hallway");
  assert.equal(out.action, "toggle");
  assert.match(out.request_id, /^[A-Za-z0-9_-]{8,80}$/);
  assert.equal(Object.prototype.hasOwnProperty.call(out, "channel"), false, "channel stays out of payloads");
  assert.equal(env.buttonNode.getAttribute("aria-busy"), "true");
  assert.equal(env.messageNode.textContent, "Sending action...");

  // A second click on the busy button is ignored, but a poll update arrives
  // while busy and must not clear the pending action state or its message.
  env.click(env.buttonNode);
  assert.equal(env.actions.length, 1);
  env.sendUpdate({
    type: "castellan:update",
    entities: {
      "sensor.temp": { state: "21.6", can_control: false, attributes: {} },
      "light.hallway": { state: "on", can_control: true, attributes: {} }
    }
  });
  assert.equal(env.buttonNode.getAttribute("aria-busy"), "true");
  assert.equal(env.messageNode.textContent, "Sending action...");

  env.sendResult({
    type: "castellan:action-result",
    request_id: out.request_id,
    entity_id: "light.hallway",
    action: "toggle",
    ok: true,
    state: "off",
    attributes: {},
    can_control: true,
    read_back: true
    , verified: false
  });
  assert.equal(env.buttonNode.hasAttribute("aria-busy"), false);
  assert.equal(env.buttonNode.disabled, false);
  assert.equal(env.messageNode.textContent, "Observed state: off");

  // Failure clears busy and displays the server error message.
  env.click(env.buttonNode);
  assert.equal(env.actions.length, 2);
  const second = env.actions[1];
  assert.notEqual(second.request_id, out.request_id);
  env.sendResult({
    type: "castellan:action-result",
    request_id: second.request_id,
    entity_id: "light.hallway",
    action: "toggle",
    ok: false,
    message: "Another action is still in progress."
  });
  assert.equal(env.buttonNode.hasAttribute("aria-busy"), false);
  assert.equal(env.messageNode.textContent, "Another action is still in progress.");
});

test("viewer controls are disabled and do not send network actions", () => {
  const env = createRuntime({
    "sensor.temp": { state: "21.5", can_control: false, attributes: {} },
    "light.hallway": { state: "on", can_control: true, attributes: {} }
  });
  assert.equal(env.viewerButton.disabled, true);
  env.click(env.viewerButton);
  assert.equal(env.actions.length, 0);
});

test("data-castellan-decimals formats numeric values and leaves non-numeric text intact", () => {
  const oneDecimal = makeElement("span", {
    "data-castellan-entity": "sensor.temp",
    "data-castellan-field": "state",
    "data-castellan-decimals": "1"
  }, "loading");
  const twoDecimals = makeElement("span", {
    "data-castellan-entity": "sensor.temp",
    "data-castellan-field": "attributes.brightness",
    "data-castellan-decimals": "2"
  }, "loading");
  const zeroDecimals = makeElement("span", {
    "data-castellan-entity": "sensor.temp",
    "data-castellan-field": "attributes.brightness",
    "data-castellan-decimals": "0"
  }, "loading");
  const nonNumeric = makeElement("span", {
    "data-castellan-entity": "light.hallway",
    "data-castellan-field": "state",
    "data-castellan-decimals": "1"
  }, "loading");
  const invalid = makeElement("span", {
    "data-castellan-entity": "sensor.temp",
    "data-castellan-field": "state",
    "data-castellan-decimals": "1.5"
  }, "loading");
  const outOfRange = makeElement("span", {
    "data-castellan-entity": "sensor.temp",
    "data-castellan-field": "state",
    "data-castellan-decimals": "99"
  }, "loading");
  const env = createRuntime({
    "sensor.temp": { state: "21.56", can_control: false, attributes: { brightness: 180.126 } },
    "light.hallway": { state: "on", can_control: true, attributes: {} }
  }, [oneDecimal, twoDecimals, zeroDecimals, nonNumeric, invalid, outOfRange]);
  assert.equal(oneDecimal.textContent, "21.6");
  assert.equal(twoDecimals.textContent, "180.13");
  assert.equal(zeroDecimals.textContent, "180");
  assert.equal(nonNumeric.textContent, "on");
  assert.equal(invalid.textContent, "21.56");
  assert.equal(outOfRange.textContent, "21.56");

  env.sendUpdate({
    type: "castellan:update",
    entities: {
      "sensor.temp": { state: 7, can_control: false, attributes: { brightness: "12.345" } },
      "light.hallway": { state: "off", can_control: true, attributes: {} }
    }
  });
  assert.equal(oneDecimal.textContent, "7.0");
  assert.equal(twoDecimals.textContent, "12.35");
  assert.equal(zeroDecimals.textContent, "12");
  assert.equal(nonNumeric.textContent, "off");
});

test("site-qualified bindings render, control and send the full binding key", () => {
  const env = createRuntime({
    "sensor.temp": { state: "21.5", can_control: false, attributes: {} },
    "light.hallway": { state: "on", can_control: true, attributes: {} },
    "site2:light.hallway": { state: "off", can_control: true, attributes: {} }
  });
  assert.equal(env.siteButtonNode.disabled, false);
  assert.equal(env.click(env.siteButtonNode), true);
  assert.equal(env.actions.length, 1);
  assert.equal(env.actions[0].entity_id, "site2:light.hallway");
  assert.equal(env.actions[0].action, "toggle");

  env.sendResult({
    type: "castellan:action-result",
    request_id: env.actions[0].request_id,
    entity_id: "site2:light.hallway",
    action: "toggle",
    ok: true,
    state: "on",
    attributes: {},
    can_control: true,
    read_back: true,
    verified: false
  });
  assert.equal(env.siteButtonNode.hasAttribute("aria-busy"), false);
});

test("tile, gauge and list rows show energy values in readable units", () => {
  const tile = (id, attrs) => makeElement("div", Object.assign({
    "data-castellan-widget": "tile",
    "data-castellan-entity": id,
    "data-castellan-history": "off"
  }, attrs || {}));
  const mwhTile = tile("sensor.mwh");
  const kwhTile = tile("sensor.kwh");
  const kwhDecimals = tile("sensor.kwh_dec", { "data-castellan-decimals": "1" });
  const gauge = makeElement("div", {
    "data-castellan-widget": "gauge",
    "data-castellan-entity": "sensor.gauge",
    "data-castellan-history": "off"
  });
  const unchanged = tile("sensor.unchanged", { "data-castellan-decimals": "0" });
  const negative = tile("sensor.negative");
  const field = tile("sensor.field", { "data-castellan-field": "state" });
  const power = tile("sensor.power");
  const unavailable = tile("sensor.gone");
  const listNode = makeElement("div", {
    "data-castellan-widget": "list",
    "data-castellan-list": "domain=sensor"
  });
  const entities = {
    "sensor.mwh": { state: "1256186", attributes: { unit_of_measurement: "Wh" } },
    "sensor.kwh": { state: "292330", attributes: { unit_of_measurement: "Wh" } },
    "sensor.kwh_dec": { state: "4513.3", attributes: { unit_of_measurement: "kWh" } },
    "sensor.gauge": { state: "24551", attributes: { unit_of_measurement: "Wh", min: 0, max: 100 } },
    "sensor.unchanged": { state: "989.4", attributes: { unit_of_measurement: "kWh" } },
    "sensor.negative": { state: -1500, attributes: { unit_of_measurement: "Wh" } },
    "sensor.field": { state: "1256186", attributes: { unit_of_measurement: "Wh" } },
    "sensor.power": { state: "1500", attributes: { unit_of_measurement: "W" } },
    "sensor.gone": { state: "unavailable", attributes: { unit_of_measurement: "Wh" } }
  };
  const lists = {
    "domain=sensor": {
      items: [
        { name: "Big", state: "1256186", unit: "Wh" },
        { name: "Power", state: "1500", unit: "W" },
        { name: "Small", state: "989.4", unit: "kWh" }
      ],
      total: 3,
      offline: false
    }
  };
  const nodes = [mwhTile, kwhTile, kwhDecimals, gauge, unchanged, negative, field, power, unavailable, listNode];
  const env = createRuntime(entities, nodes, lists);
  assert.equal(env.hello.data.channel, CHANNEL);
  assert.equal(mwhTile.castellanParts.value.textContent, "1.26 MWh");
  assert.equal(kwhTile.castellanParts.value.textContent, "292.3 kWh");
  assert.equal(kwhDecimals.castellanParts.value.textContent, "4.51 MWh");
  assert.equal(gauge.castellanParts.value.textContent, "24.6 kWh");
  assert.equal(unchanged.castellanParts.value.textContent, "989 kWh");
  assert.equal(negative.castellanParts.value.textContent, "-1.5 kWh");
  assert.equal(field.castellanParts.value.textContent, "1256186");
  assert.equal(power.castellanParts.value.textContent, "1500 W");
  assert.equal(unavailable.castellanParts.value.textContent, "Unavailable");
  const rows = listNode.children[0].children;
  assert.equal(rows[0].children[1].textContent, " 1.26 MWh");
  assert.equal(rows[1].children[1].textContent, " 1500 W");
  assert.equal(rows[2].children[1].textContent, " 989.4 kWh");
});

test("tile, gauge and plain bindings multiply state and override the unit", () => {
  const tile = (id, attrs) => makeElement("div", Object.assign({
    "data-castellan-widget": "tile",
    "data-castellan-entity": id,
    "data-castellan-history": "off"
  }, attrs || {}));
  const gasTile = tile("sensor.gas", {
    "data-castellan-multiply": "10.713",
    "data-castellan-unit": "kWh",
    "data-castellan-decimals": "2"
  });
  const noDecimals = tile("sensor.gas", {
    "data-castellan-multiply": "10.713"
  });
  const gauge = makeElement("div", {
    "data-castellan-widget": "gauge",
    "data-castellan-entity": "sensor.gas",
    "data-castellan-history": "off",
    "data-castellan-multiply": "10.713",
    "data-castellan-unit": "kWh",
    "data-castellan-decimals": "1",
    "data-castellan-min": "0",
    "data-castellan-max": "100"
  });
  const unitOnly = tile("sensor.gas", {
    "data-castellan-unit": "kWh",
    "data-castellan-decimals": "1"
  });
  const fieldTile = tile("sensor.gas", {
    "data-castellan-field": "state",
    "data-castellan-multiply": "10.713",
    "data-castellan-unit": "kWh",
    "data-castellan-decimals": "2"
  });
  const fieldGauge = makeElement("div", {
    "data-castellan-widget": "gauge",
    "data-castellan-entity": "sensor.gas",
    "data-castellan-history": "off",
    "data-castellan-field": "state",
    "data-castellan-multiply": "10.713",
    "data-castellan-unit": "kWh",
    "data-castellan-decimals": "1",
    "data-castellan-min": "0",
    "data-castellan-max": "100"
  });
  const fieldFriendly = tile("sensor.gas", {
    "data-castellan-field": "attributes.friendly_name",
    "data-castellan-multiply": "10.713",
    "data-castellan-unit": "kWh"
  });
  const plain = makeElement("span", {
    "data-castellan-entity": "sensor.gas",
    "data-castellan-multiply": "10.713",
    "data-castellan-unit": "kWh",
    "data-castellan-decimals": "2"
  }, "loading");
  const plainFriendly = makeElement("span", {
    "data-castellan-entity": "sensor.gas",
    "data-castellan-field": "attributes.friendly_name",
    "data-castellan-multiply": "10.713",
    "data-castellan-unit": "kWh"
  }, "loading");
  const invalid = tile("sensor.energy", { "data-castellan-multiply": "abc" });
  const nonFinite = tile("sensor.energy", { "data-castellan-multiply": "Infinity" });
  const empty = tile("sensor.energy", { "data-castellan-multiply": "" });
  const skippedEnergy = tile("sensor.energy", { "data-castellan-multiply": "1" });
  const warnRaw = tile("sensor.gas", {
    "data-castellan-multiply": "10.713",
    "data-castellan-warn-above": "20"
  });
  const env = createRuntime({
    "sensor.gas": { state: "12.3", friendly_name: "Gas meter", attributes: { unit_of_measurement: "m\u00b3" } },
    "sensor.energy": { state: "1256186", attributes: { unit_of_measurement: "Wh" } }
  }, [gasTile, noDecimals, gauge, unitOnly, fieldTile, fieldGauge, fieldFriendly, plain, plainFriendly, invalid, nonFinite, empty, skippedEnergy, warnRaw]);
  assert.equal(gasTile.castellanParts.value.textContent, "131.77 kWh");
  assert.equal(noDecimals.castellanParts.value.textContent, "131.7699 m\u00b3");
  assert.equal(gauge.castellanParts.value.textContent, "131.8 kWh");
  assert.equal(gauge.castellanParts.fill.style.width, "12.3%");
  assert.equal(unitOnly.castellanParts.value.textContent, "12.3 kWh");
  assert.equal(fieldTile.castellanParts.value.textContent, "131.77 kWh");
  assert.equal(fieldGauge.castellanParts.value.textContent, "131.8 kWh");
  assert.equal(fieldGauge.castellanParts.fill.style.width, "12.3%");
  assert.equal(fieldFriendly.castellanParts.value.textContent, "Gas meter");
  assert.equal(plain.textContent, "131.77 kWh");
  assert.equal(plainFriendly.textContent, "Gas meter");
  assert.equal(invalid.castellanParts.value.textContent, "1.26 MWh");
  assert.equal(nonFinite.castellanParts.value.textContent, "1.26 MWh");
  assert.equal(empty.castellanParts.value.textContent, "1.26 MWh");
  assert.equal(skippedEnergy.castellanParts.value.textContent, "1256186 Wh");
  assert.equal(warnRaw.hasAttribute("data-castellan-alert"), false, "warn threshold compares the raw state");

  env.sendUpdate({
    type: "castellan:update",
    entities: {
      "sensor.gas": { state: "21", friendly_name: "Gas meter", attributes: { unit_of_measurement: "m\u00b3" } },
      "sensor.energy": { state: "2000", attributes: { unit_of_measurement: "Wh" } }
    }
  });
  assert.equal(gasTile.castellanParts.value.textContent, "224.97 kWh");
  assert.equal(fieldTile.castellanParts.value.textContent, "224.97 kWh");
  assert.equal(fieldGauge.castellanParts.value.textContent, "225.0 kWh");
  assert.equal(fieldFriendly.castellanParts.value.textContent, "Gas meter");
  assert.equal(plain.textContent, "224.97 kWh");
  assert.equal(plainFriendly.textContent, "Gas meter");
  assert.equal(warnRaw.getAttribute("data-castellan-alert"), "true");
});

test("history stays in raw energy units and names the unit in its summary", () => {
  const history = makeElement("div", {
    "data-castellan-widget": "history",
    "data-castellan-entity": "sensor.energy"
  });
  const env = createRuntime({
    "sensor.energy": { state: "2500", attributes: { unit_of_measurement: "Wh" } }
  }, [history]);
  assert.equal(history.castellanParts.value.textContent, "2500 Wh");
  const box = history.children.find((child) => child.className === "castellan-history");
  const tabs = box.children.find((child) => child.className === "castellan-tabs");
  tabs.children[0].click();
  const request = env.actions.find((item) => item.type === "castellan:history");
  assert.ok(request, "history widget requests its data");
  env.sendResult({
    type: "castellan:history-result",
    request_id: request.request_id,
    ok: true,
    data: { kind: "number", start: 0, end: 3600, min: 100, max: 2500, values: [100, 2500] }
  });
  const chart = box.children.find((child) => child.className === "castellan-chart");
  const summary = chart.children.find((child) => child.className === "castellan-range");
  assert.match(summary.textContent, /Min 100 \u00b7 max 2500 Wh$/);
});


function findClass(node, className) {
  const found = [];
  const visit = (current) => {
    if (!current) return;
    if (String(current.className || "").split(/\s+/).includes(className)) found.push(current);
    for (const child of current.children || []) visit(child);
  };
  visit(node);
  return found;
}

function cycleWidget(attrs) {
  return makeElement("div", Object.assign({
    "data-castellan-widget": "cycle",
    "data-castellan-entity": "sensor.gas",
    "data-castellan-cycle-start": "06-13",
    "data-castellan-multiply": "10.713",
    "data-castellan-unit": "kWh",
    "data-castellan-decimals": "1"
  }, attrs || {}));
}

test("cycle widget renders labelled totals with display conversion and an up forecast", () => {
  const cycle = cycleWidget({
    "data-castellan-label-current": "Now",
    "data-castellan-label-previous": "Before",
    "data-castellan-label-forecast": "Later"
  });
  const env = createRuntime({
    "sensor.gas": { state: "100", attributes: { unit_of_measurement: "m\u00b3" } }
  }, [cycle]);
  assert.deepEqual(
    findClass(cycle, "castellan-cycle-value").map((node) => node.textContent),
    ["Loading...", "Loading...", "Loading..."]
  );
  assert.equal(cycle.children.some((child) => child.tagName === "BUTTON"), false);
  assert.equal(findClass(cycle, "castellan-more").length, 0);
  assert.equal(findClass(cycle, "castellan-history").length, 0);

  env.intervals.forEach((fn) => fn());
  const request = env.actions.find((item) => item.type === "castellan:cycle");
  assert.ok(request, "cycle widget requests its totals");
  assert.equal(request.entity_id, "sensor.gas");
  assert.equal(request.cycle_start, "06-13");
  assert.equal(env.actions.some((item) => item.type === "castellan:history"), false);
  assert.equal(env.actions.some((item) => /castellan:action/.test(item.type)), false);

  env.sendResult({
    type: "castellan:cycle-result",
    request_id: request.request_id,
    ok: true,
    data: { previous_to_date: 70, current: 100, previous: 80, prediction: 90 }
  });
  const labels = findClass(cycle, "castellan-cycle-label").map((node) => node.textContent);
  assert.deepEqual(labels, ["Now", "Before", "Later"]);
  const rows = findClass(cycle, "castellan-cycle-row");
  assert.equal(rows[0].children.find((n) => n.className === "castellan-cycle-value").textContent, "1071.3 kWh");
  assert.equal(rows[1].children.find((n) => n.className === "castellan-cycle-value").textContent, "857.0 kWh");
  assert.equal(rows[2].children.find((n) => n.className === "castellan-cycle-value").textContent, "964.2 kWh");
  const delta = findClass(cycle, "castellan-cycle-delta")[0];
  assert.equal(delta.textContent, "+13 %");
  assert.match(delta.className, /castellan-cycle-up/);
  assert.equal(findClass(cycle, "castellan-note")[0].textContent, "");
});

test("cycle widget shows a down forecast and default labels", () => {
  const cycle = cycleWidget();
  const env = createRuntime({
    "sensor.gas": { state: "100", attributes: { unit_of_measurement: "m\u00b3" } }
  }, [cycle]);
  env.intervals.forEach((fn) => fn());
  const request = env.actions.find((item) => item.type === "castellan:cycle");
  env.sendResult({
    type: "castellan:cycle-result",
    request_id: request.request_id,
    ok: true,
    data: { previous_to_date: 50, current: 40, previous: 100, prediction: 92 }
  });
  const labels = findClass(cycle, "castellan-cycle-label").map((node) => node.textContent);
  assert.deepEqual(labels, ["Current period", "Previous period", "Forecast"]);
  const delta = findClass(cycle, "castellan-cycle-delta")[0];
  assert.equal(delta.textContent, "-8 %");
  assert.match(delta.className, /castellan-cycle-down/);
});

test("cycle widget shows unavailable on errors and bad results", () => {
  const cycle = cycleWidget();
  const env = createRuntime({
    "sensor.gas": { state: "100", attributes: { unit_of_measurement: "m\u00b3" } }
  }, [cycle]);
  env.intervals.forEach((fn) => fn());
  const request = env.actions.find((item) => item.type === "castellan:cycle");
  env.sendResult({
    type: "castellan:cycle-result",
    request_id: request.request_id,
    ok: false
  });
  assert.equal(findClass(cycle, "castellan-note")[0].textContent, "Period total is not available.");

  env.intervals.forEach((fn) => fn());
  const retry = env.actions.filter((item) => item.type === "castellan:cycle").pop();
  env.sendResult({
    type: "castellan:cycle-result",
    request_id: retry.request_id,
    ok: true,
    data: { previous_to_date: 50, current: "bad", previous: 100, prediction: 92 }
  });
  assert.equal(findClass(cycle, "castellan-note")[0].textContent, "Period total is not available.");

  const invalid = cycleWidget({ "data-castellan-cycle-start": "6-13" });
  const envInvalid = createRuntime({
    "sensor.gas": { state: "100", attributes: { unit_of_measurement: "m\u00b3" } }
  }, [invalid]);
  assert.equal(findClass(invalid, "castellan-note")[0].textContent, "Period total is not available.");
  assert.equal(envInvalid.actions.some((item) => item.type === "castellan:cycle"), false);
});

test("cycle widget clears totals on visibility loss and ignores delayed results", () => {
  const cycle = cycleWidget();
  const gas = { state: "100", attributes: { unit_of_measurement: "m\u00b3" } };
  const env = createRuntime({ "sensor.gas": gas }, [cycle]);
  env.intervals.forEach((fn) => fn());
  const first = env.actions.filter((item) => item.type === "castellan:cycle").pop();
  env.sendResult({
    type: "castellan:cycle-result",
    request_id: first.request_id,
    ok: true,
    data: { previous_to_date: 70, current: 100, previous: 80, prediction: 90 }
  });
  assert.equal(findClass(cycle, "castellan-cycle-current")[0].children.find((n) => n.className === "castellan-cycle-value").textContent, "1071.3 kWh");

  env.sendUpdate({ type: "castellan:update", entities: {} });
  assert.deepEqual(
    findClass(cycle, "castellan-cycle-value").map((node) => node.textContent),
    ["Unavailable", "Unavailable", "Unavailable"]
  );
  assert.equal(findClass(cycle, "castellan-note")[0].textContent, "Period total is not available.");

  // A delayed result from before the visibility loss must not repopulate totals.
  env.sendResult({
    type: "castellan:cycle-result",
    request_id: first.request_id,
    ok: true,
    data: { previous_to_date: 70, current: 999, previous: 80, prediction: 999 }
  });
  assert.deepEqual(
    findClass(cycle, "castellan-cycle-value").map((node) => node.textContent),
    ["Unavailable", "Unavailable", "Unavailable"]
  );

  env.sendUpdate({ type: "castellan:update", entities: { "sensor.gas": gas } });
  const requests = env.actions.filter((item) => item.type === "castellan:cycle");
  assert.equal(requests.length, 2, "visibility restored requests fresh values");
  const second = requests[1];
  assert.notEqual(second.request_id, first.request_id);
  env.sendResult({
    type: "castellan:cycle-result",
    request_id: second.request_id,
    ok: true,
    data: { previous_to_date: 70, current: 10, previous: 8, prediction: 9 }
  });
  assert.equal(findClass(cycle, "castellan-cycle-current")[0].children.find((n) => n.className === "castellan-cycle-value").textContent, "107.1 kWh");
});

test("cycle widget keeps current and shows unavailable rows when previous or forecast is null", () => {
  const cycle = cycleWidget();
  const env = createRuntime({
    "sensor.gas": { state: "100", attributes: { unit_of_measurement: "m\u00b3" } }
  }, [cycle]);
  env.intervals.forEach((fn) => fn());
  const request = env.actions.filter((item) => item.type === "castellan:cycle").pop();
  env.sendResult({
    type: "castellan:cycle-result",
    request_id: request.request_id,
    ok: true,
    data: { previous_to_date: null, current: 10, previous: null, prediction: null }
  });
  const values = findClass(cycle, "castellan-cycle-value").map((node) => node.textContent);
  assert.equal(values[0], "107.1 kWh");
  assert.equal(values[1], "Unavailable");
  assert.equal(values[2], "Unavailable");
  const delta = findClass(cycle, "castellan-cycle-delta")[0];
  assert.equal(delta.textContent, "");
  assert.doesNotMatch(delta.className, /castellan-cycle-(up|down)/);
  assert.equal(findClass(cycle, "castellan-note")[0].textContent, "");
});

test("clicks inside a cycle widget do not trigger an enclosing action", () => {
  const outer = makeElement("div", {
    "data-castellan-entity": "light.hallway",
    "data-castellan-action": "toggle"
  }, "");
  const cycle = cycleWidget();
  outer.appendChild(cycle);
  const env = createRuntime({
    "sensor.gas": { state: "100", attributes: { unit_of_measurement: "m\u00b3" } },
    "light.hallway": { state: "off", can_control: true, attributes: {} }
  }, [outer, cycle]);
  const value = findClass(cycle, "castellan-cycle-value")[0];
  env.click(value);
  assert.equal(env.actions.some((item) => item.type === "castellan:action"), false);
});

test("cycle roots with action attributes stay read-only and clear revoked totals", () => {
  const outer = makeElement("div", {
    "data-castellan-entity": "light.hallway",
    "data-castellan-action": "toggle"
  }, "");
  const cycle = cycleWidget({ "data-castellan-action": "toggle" });
  outer.appendChild(cycle);
  const env = createRuntime({
    "sensor.gas": { state: "100", site_id: "site-a", can_control: true, attributes: { unit_of_measurement: "m\u00b3" } },
    "light.hallway": { state: "off", can_control: true, attributes: {} }
  }, [outer, cycle]);
  env.intervals.forEach((fn) => fn());
  const request = env.actions.filter((item) => item.type === "castellan:cycle").pop();
  assert.ok(request, "cycle root still requests totals with an action attribute");
  env.sendResult({
    type: "castellan:cycle-result",
    request_id: request.request_id,
    ok: true,
    data: { previous_to_date: 70, current: 100, previous: 80, prediction: 90 }
  });
  assert.equal(
    findClass(cycle, "castellan-cycle-current")[0].children.find((n) => n.className === "castellan-cycle-value").textContent,
    "1071.3 kWh"
  );
  env.click(findClass(cycle, "castellan-cycle-value")[0]);
  env.click(cycle);
  assert.equal(env.actions.some((item) => item.type === "castellan:action"), false);

  env.sendUpdate({ type: "castellan:update", entities: {} });
  assert.deepEqual(
    findClass(cycle, "castellan-cycle-value").map((node) => node.textContent),
    ["Unavailable", "Unavailable", "Unavailable"]
  );
  assert.equal(findClass(cycle, "castellan-note")[0].textContent, "Period total is not available.");
});

test("cycle widget clears totals and re-requests when the resolved site changes", () => {
  const cycle = cycleWidget();
  const gasA = { state: "100", site_id: "site-a", attributes: { unit_of_measurement: "m\u00b3" } };
  const gasB = { state: "100", site_id: "site-b", attributes: { unit_of_measurement: "m\u00b3" } };
  const env = createRuntime({ "sensor.gas": gasA }, [cycle]);
  env.intervals.forEach((fn) => fn());
  const first = env.actions.filter((item) => item.type === "castellan:cycle").pop();
  assert.equal(first.site_id, "site-a");
  env.sendResult({
    type: "castellan:cycle-result",
    request_id: first.request_id,
    ok: true,
    data: { previous_to_date: 70, current: 100, previous: 80, prediction: 90 }
  });
  assert.equal(
    findClass(cycle, "castellan-cycle-current")[0].children.find((n) => n.className === "castellan-cycle-value").textContent,
    "1071.3 kWh"
  );

  env.sendUpdate({ type: "castellan:update", entities: { "sensor.gas": gasB } });
  const requests = env.actions.filter((item) => item.type === "castellan:cycle");
  assert.equal(requests.length, 2, "source change requests fresh totals");
  const second = requests[1];
  assert.notEqual(second.request_id, first.request_id);
  assert.equal(second.site_id, "site-b", "site switch request is pinned to the newly displayed site");
  const cleared = findClass(cycle, "castellan-cycle-value").map((node) => node.textContent);
  assert.ok(cleared.every((text) => text === "Loading..." || text === "Unavailable"), cleared.join(","));

  env.sendResult({
    type: "castellan:cycle-result",
    request_id: first.request_id,
    ok: true,
    data: { previous_to_date: 70, current: 999, previous: 80, prediction: 999 }
  });
  assert.deepEqual(
    findClass(cycle, "castellan-cycle-value").map((node) => node.textContent),
    cleared,
    "delayed old-site result must not repopulate totals"
  );

  env.sendResult({
    type: "castellan:cycle-result",
    request_id: second.request_id,
    ok: true,
    data: { previous_to_date: 70, current: 10, previous: 8, prediction: 9 }
  });
  assert.equal(
    findClass(cycle, "castellan-cycle-current")[0].children.find((n) => n.className === "castellan-cycle-value").textContent,
    "107.1 kWh"
  );
});

test("cycle widget does not refresh or accept results while withheld", () => {
  const cycle = cycleWidget();
  const gas = { state: "100", site_id: "site-a", attributes: { unit_of_measurement: "m\u00b3" } };
  const env = createRuntime({ "sensor.gas": gas }, [cycle]);
  env.intervals.forEach((fn) => fn());
  const request = env.actions.filter((item) => item.type === "castellan:cycle").pop();
  assert.ok(request);
  env.sendUpdate({ type: "castellan:update", entities: {} });
  const count = env.actions.filter((item) => item.type === "castellan:cycle").length;
  env.intervals.forEach((fn) => fn());
  assert.equal(
    env.actions.filter((item) => item.type === "castellan:cycle").length,
    count,
    "refresh must be suppressed while withheld"
  );
  env.sendResult({
    type: "castellan:cycle-result",
    request_id: request.request_id,
    ok: true,
    data: { previous_to_date: 70, current: 100, previous: 80, prediction: 90 }
  });
  assert.deepEqual(
    findClass(cycle, "castellan-cycle-value").map((node) => node.textContent),
    ["Unavailable", "Unavailable", "Unavailable"]
  );
  assert.equal(env.actions.filter((item) => item.type === "castellan:cycle").length, count);
});
