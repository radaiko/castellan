/* Castellan trusted dashboard runtime. Source-available, All Rights Reserved (see LICENSE). */
(function () {
  "use strict";

  var config = window.__CASTELLAN_LIVE__ || {};
  var channel = "";
  var prefix = "#castellan-channel=";
  try {
    var hash = String(window.location.hash || "");
    if (hash.indexOf(prefix) === 0) {
      channel = hash.slice(prefix.length);
    }
  } catch (err) {
    channel = "";
  }
  if (!/^[A-Za-z0-9_-]{16,80}$/.test(channel)) {
    channel = "";
  }
  var ACTIONS = Object.create(null);
  ACTIONS.toggle = true;
  ACTIONS.turn_on = true;
  ACTIONS.turn_off = true;
  var ENTITY_RE = /^(?:[A-Za-z0-9_-]{1,80}:)?[a-z_][a-z0-9_]*\.[a-z0-9_]+$/;
  var REQUEST_RE = /^[A-Za-z0-9_-]{8,80}$/;
  var pending = Object.create(null);
  var entities = sanitizeEntities(config.entities);
  var lists = sanitizeEntries(config.lists);
  // Live updates and action requests travel only over this dedicated
  // MessagePort. The port is transferred once, in a hello message carrying the
  // per-load secret channel from the iframe fragment. An attacker document
  // loaded later in the same frame has a new Window and never receives that
  // port, and parent -> frame window messages are never trusted or used.
  var port = null;
  // False while the app cannot reach Castellan, so old values are not shown as current.
  var connected = true;
  var TOGGLE_DOMAINS = /^(?:[A-Za-z0-9_-]{1,80}:)?(?:switch|light|fan|input_boolean)\./;
  var NOTES = {
    offline: "Offline \u00b7 last known value",
    disconnected: "No connection \u00b7 last known value"
  };

  function sanitizeEntries(raw) {
    var out = Object.create(null);
    if (raw && typeof raw === "object" && !Array.isArray(raw)) {
      Object.keys(raw).forEach(function (key) {
        if (raw[key] && Array.isArray(raw[key].items)) {
          out[key] = raw[key];
        }
      });
    }
    return out;
  }

  function sanitizeEntities(raw) {
    var out = {};
    if (!raw || typeof raw !== "object" || Array.isArray(raw)) {
      return out;
    }
    var keys = Object.keys(raw);
    for (var i = 0; i < keys.length; i += 1) {
      var key = keys[i];
      if (!ENTITY_RE.test(key)) {
        continue;
      }
      var info = raw[key];
      if (!info || typeof info !== "object" || Array.isArray(info)) {
        continue;
      }
      out[key] = info;
    }
    return out;
  }

  function formatValue(value) {
    if (value === null || value === undefined) {
      return "";
    }
    if (typeof value === "object") {
      try {
        return JSON.stringify(value);
      } catch (err) {
        return "";
      }
    }
    return String(value);
  }

  function parseDecimals(node) {
    var raw = node.getAttribute("data-castellan-decimals");
    if (raw === null) {
      return null;
    }
    raw = String(raw).trim();
    if (!/^\d{1,2}$/.test(raw)) {
      return null;
    }
    var decimals = Number(raw);
    if (decimals > 20) {
      return null;
    }
    return decimals;
  }

  function numericValue(value) {
    if (typeof value === "number" && isFinite(value)) {
      return value;
    }
    if (typeof value === "string") {
      var trimmed = value.trim();
      if (/^[+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?$/.test(trimmed)) {
        var parsed = Number(trimmed);
        if (isFinite(parsed)) {
          return parsed;
        }
      }
    }
    return null;
  }

  function formatFieldValue(value, decimals) {
    if (decimals !== null) {
      var numeric = numericValue(value);
      if (numeric !== null) {
        return numeric.toFixed(decimals);
      }
    }
    return formatValue(value);
  }

  function parseMultiply(node) {
    return numericValue(node.getAttribute("data-castellan-multiply"));
  }

  function multiplyText(value, factor, decimals) {
    var numeric = numericValue(value);
    if (numeric === null) {
      return null;
    }
    var result = numeric * factor;
    if (!isFinite(result)) {
      return null;
    }
    if (decimals !== null) {
      return result.toFixed(decimals);
    }
    // Trim binary floating point noise (e.g. 16.069499999999998).
    return String(Number(result.toPrecision(15)));
  }

  function parseUnit(node) {
    var raw = node.getAttribute("data-castellan-unit");
    if (raw === null) {
      return "";
    }
    return String(raw).trim();
  }

  var ENERGY_UNITS = ["Wh", "kWh", "MWh"];

  // Energy values step up one unit per 1000; null means unchanged.
  function energyText(value, unit) {
    var index = ENERGY_UNITS.indexOf(unit);
    if (index === -1) {
      return null;
    }
    var numeric = numericValue(value);
    if (numeric === null) {
      return null;
    }
    var next = index;
    while (next < ENERGY_UNITS.length - 1 && Math.abs(numeric) >= 1000) {
      numeric /= 1000;
      next += 1;
    }
    if (next === index) {
      return null;
    }
    return numeric.toFixed(next === 1 ? 1 : 2) + " " + ENERGY_UNITS[next];
  }

  function getField(info, path, decimals) {
    if (!info) {
      return "";
    }
    var field = path || "state";
    if (field === "state") {
      return formatFieldValue(info.state, decimals);
    }
    if (field === "friendly_name" || field === "attributes.friendly_name") {
      return formatFieldValue(info.friendly_name, decimals);
    }
    if (field === "last_updated") {
      return formatFieldValue(info.last_updated, decimals);
    }
    if (field.indexOf("attributes.") === 0) {
      var key = field.slice("attributes.".length);
      var attrs = info.attributes && typeof info.attributes === "object" ? info.attributes : {};
      if (Object.prototype.hasOwnProperty.call(attrs, key)) {
        return formatFieldValue(attrs[key], decimals);
      }
    }
    return "";
  }

  function setMessage(entityId, message) {
    var nodes = document.querySelectorAll("[data-castellan-message-for]");
    for (var i = 0; i < nodes.length; i += 1) {
      if (nodes[i].getAttribute("data-castellan-message-for") === entityId) {
        nodes[i].textContent = message;
      }
    }
  }

  function statusOf(info) {
    if (!info || info.state === null || info.state === "unavailable" || info.state === "unknown") {
      return "unavailable";
    }
    if (!connected) {
      return "disconnected";
    }
    return info.live === false ? "offline" : "";
  }

  function isAlert(node, info) {
    if (!info) {
      return false;
    }
    var states = node.getAttribute("data-castellan-warn-state");
    if (states !== null && String(states).split(",").map(function (s) { return s.trim(); }).indexOf(String(info.state)) !== -1) {
      return true;
    }
    var value = numericValue(getField(info, node.getAttribute("data-castellan-field"), null));
    if (value === null) {
      return false;
    }
    var above = numericValue(node.getAttribute("data-castellan-warn-above"));
    var below = numericValue(node.getAttribute("data-castellan-warn-below"));
    return (above !== null && value > above) || (below !== null && value < below);
  }

  function mark(node, name, value) {
    if (value) {
      node.setAttribute(name, value);
    } else {
      node.removeAttribute(name);
    }
  }

  function addPart(node, tag, className) {
    var part = document.createElement(tag);
    part.className = className;
    node.appendChild(part);
    return part;
  }

  var CONDITION_RE = /^\s*((?:[A-Za-z0-9_-]{1,80}:)?[a-z_][a-z0-9_]*\.[a-z0-9_]+)\s+(=|!=|>=|<=|>|<)\s+(.{1,100}?)\s*$/;

  // Unknown, unavailable or invisible entities and malformed conditions hide.
  function conditionMet(raw) {
    var match = CONDITION_RE.exec(String(raw));
    var info = match ? entities[match[1]] : null;
    if (!match || statusOf(info) === "unavailable") {
      return false;
    }
    var op = match[2];
    var actual = formatValue(info.state);
    if (op === "=" || op === "!=") {
      return (actual === match[3]) === (op === "=");
    }
    var left = numericValue(actual);
    var right = numericValue(match[3]);
    if (left === null || right === null) {
      return false;
    }
    return op === ">" ? left > right : op === "<" ? left < right : op === ">=" ? left >= right : left <= right;
  }

  // An element is visible only if neither its condition, its section nor its
  // tab hides it.
  function setHidden(node, reason, hide) {
    var reasons = node.castellanHidden || (node.castellanHidden = {});
    reasons[reason] = hide;
    if (reasons.when || reasons.section || reasons.tab || reasons.card) {
      node.setAttribute("hidden", "");
    } else {
      node.removeAttribute("hidden");
    }
  }

  function each(selector, fn) {
    var nodes = document.querySelectorAll(selector);
    for (var i = 0; i < nodes.length; i += 1) {
      fn(nodes[i], i);
    }
  }

  function applyConditions() {
    each("[data-castellan-show-when]", function (node) {
      setHidden(node, "when", !conditionMet(node.getAttribute("data-castellan-show-when")));
    });
  }

  function makeButton(className, text) {
    var button = document.createElement("button");
    button.setAttribute("type", "button");
    button.className = className;
    button.textContent = text;
    return button;
  }

  function setExpanded(name, open) {
    each("[data-castellan-section]", function (node) {
      if (node.getAttribute("data-castellan-section") === name) {
        setHidden(node, "section", !open);
      }
    });
    each("[data-castellan-toggle-section]", function (node) {
      if (node.getAttribute("data-castellan-toggle-section") === name) {
        node.setAttribute("aria-expanded", open ? "true" : "false");
      }
    });
  }

  function buildSections() {
    var open = Object.create(null);
    each("[data-castellan-section]", function (node) {
      var name = node.getAttribute("data-castellan-section");
      open[name] = open[name] || node.hasAttribute("data-castellan-open");
    });
    Object.keys(open).forEach(function (name) {
      setExpanded(name, open[name]);
    });
    each("[data-castellan-toggle-section]", function (node) {
      var name = node.getAttribute("data-castellan-toggle-section");
      node.addEventListener("click", function (event) {
        event.preventDefault();
        setExpanded(name, node.getAttribute("aria-expanded") !== "true");
      });
    });
  }

  function buildTabs() {
    each("[data-castellan-tabs]", function (container) {
      var panels = Array.prototype.filter.call(container.children, function (child) {
        return child.hasAttribute("data-castellan-tab");
      });
      if (!panels.length) {
        return;
      }
      var bar = document.createElement("div");
      bar.className = "castellan-tabs";
      bar.setAttribute("role", "tablist");
      var buttons = panels.map(function (panel, index) {
        var button = makeButton("castellan-tab", panel.getAttribute("data-castellan-tab"));
        button.setAttribute("role", "tab");
        panel.setAttribute("role", "tabpanel");
        button.addEventListener("click", function () {
          select(index);
        });
        bar.appendChild(button);
        return button;
      });
      function select(active) {
        panels.forEach(function (panel, index) {
          setHidden(panel, "tab", index !== active);
          buttons[index].setAttribute("aria-selected", index === active ? "true" : "false");
        });
      }
      container.insertBefore(bar, container.firstChild);
      select(0);
    });
  }

  function buildCard(node, label) {
    var collapsible = node.getAttribute("data-castellan-collapsible");
    var title = collapsible === null ? document.createElement("div") : makeButton("", "");
    title.className = "castellan-title";
    title.textContent = label;
    node.insertBefore(title, node.firstChild);
    if (collapsible === null) {
      return;
    }
    function set(open) {
      title.setAttribute("aria-expanded", open ? "true" : "false");
      Array.prototype.forEach.call(node.children, function (child) {
        if (child !== title) {
          setHidden(child, "card", !open);
        }
      });
    }
    title.addEventListener("click", function () {
      set(title.getAttribute("aria-expanded") !== "true");
    });
    set(collapsible === "open");
  }

  var SVG = "http://www.w3.org/2000/svg";
  var RANGES = { "24h": "24 h", "7d": "7 d" };
  var historyPending = Object.create(null);
  var cyclePending = Object.create(null);

  function svgNode(parent, tag, attributes) {
    var node = document.createElementNS(SVG, tag);
    Object.keys(attributes).forEach(function (key) {
      node.setAttribute(key, attributes[key]);
    });
    parent.appendChild(node);
    return node;
  }

  function shortNumber(value) {
    return String(Math.round(value * 100) / 100);
  }

  function when(seconds, range) {
    var date = new Date(seconds * 1000);
    return range === "7d" ? date.toLocaleDateString() : date.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  }

  function drawChart(panel, data) {
    var chart = panel.chart;
    chart.textContent = "";
    var span = data.end - data.start;
    var svg = svgNode(chart, "svg", { viewBox: "0 0 320 80", preserveAspectRatio: "none", role: "img" });
    var summary = "";
    if (data.kind === "number") {
      var low = data.min;
      var height = data.max - data.min || 1;
      var run = [];
      var flush = function () {
        if (run.length) {
          svgNode(svg, "polyline", { points: run.join(" "), fill: "none", stroke: "currentColor", "stroke-width": "2", "vector-effect": "non-scaling-stroke" });
        }
        run = [];
      };
      data.values.forEach(function (value, index) {
        if (typeof value !== "number") {
          flush();
          return;
        }
        run.push((index * 320 / (data.values.length - 1)) + "," + (76 - (value - low) / height * 72));
      });
      flush();
      var summaryUnit = "";
      var info = entities[panel.entityId];
      if (info && info.attributes && ENERGY_UNITS.indexOf(info.attributes.unit_of_measurement) !== -1) {
        summaryUnit = " " + info.attributes.unit_of_measurement;
      }
      summary = "Min " + shortNumber(data.min) + " \u00b7 max " + shortNumber(data.max) + summaryUnit;
    } else if (data.segments.length) {
      var colors = Object.create(null);
      var palette = ["#d97706", "#059669", "#9333ea", "#dc2626"];
      var next = 0;
      colors.on = "currentColor";
      colors.off = "#8b949e";
      data.segments.forEach(function (segment) {
        var value = String(segment[2]);
        if (!colors[value]) {
          colors[value] = palette[next % palette.length];
          next += 1;
        }
        var rect = svgNode(svg, "rect", { x: (segment[0] - data.start) / span * 320, y: 24, height: 32, width: Math.max(0.5, (segment[1] - segment[0]) / span * 320), fill: colors[value] });
        svgNode(rect, "title", {}).textContent = value + " from " + when(segment[0], panel.range);
      });
      summary = Object.keys(colors).filter(function (value) {
        return data.segments.some(function (segment) { return String(segment[2]) === value; });
      }).join(" \u00b7 ");
    } else {
      chart.textContent = "No history.";
      return;
    }
    svg.setAttribute("aria-label", summary);
    var line = addPart(chart, "div", "castellan-range");
    line.textContent = when(data.start, panel.range) + " \u2192 now \u00b7 " + summary;
  }

  function requestHistory(panel) {
    if (!port) {
      panel.chart.textContent = "History needs the Castellan app.";
      return;
    }
    var requestId = makeRequestId();
    panel.requestId = requestId;
    historyPending[requestId] = panel;
    port.postMessage({ type: "castellan:history", request_id: requestId, entity_id: panel.entityId, range: panel.range });
  }

  function buildHistoryPanel(node, entityId) {
    var box = addPart(node, "div", "castellan-history");
    var panel = { entityId: entityId, range: node.getAttribute("data-castellan-range") === "7d" ? "7d" : "24h" };
    var bar = addPart(box, "div", "castellan-tabs");
    var buttons = Object.keys(RANGES).map(function (range) {
      var button = makeButton("castellan-tab", RANGES[range]);
      button.setAttribute("aria-selected", range === panel.range ? "true" : "false");
      button.addEventListener("click", function () {
        panel.range = range;
        buttons.forEach(function (other) {
          other.setAttribute("aria-selected", other === button ? "true" : "false");
        });
        panel.chart.textContent = "Loading\u2026";
        requestHistory(panel);
      });
      bar.appendChild(button);
      return button;
    });
    panel.chart = addPart(box, "div", "castellan-chart");
    panel.chart.textContent = "Loading\u2026";
    panel.box = box;
    requestHistory(panel);
    setInterval(function () {
      if (box.offsetParent !== null) {
        requestHistory(panel);
      }
    }, 300000);
    return panel;
  }

  // Tiles and gauges open their history on demand.
  function addHistoryToggle(node, entityId) {
    var panel = null;
    var button = makeButton("castellan-more", "History");
    button.setAttribute("aria-expanded", "false");
    node.appendChild(button);
    function toggle() {
      var open = button.getAttribute("aria-expanded") !== "true";
      button.setAttribute("aria-expanded", open ? "true" : "false");
      if (!panel) {
        panel = buildHistoryPanel(node, entityId);
      } else {
        setHidden(panel.box, "section", !open);
        if (open) {
          requestHistory(panel);
        }
      }
    }
    node.addEventListener("click", function (event) {
      var target = event.target;
      if (target === button || !(target.closest && target.closest("button, .castellan-history"))) {
        toggle();
      }
    });
  }

  var CYCLE_START_RE = /^(?:0[1-9]|1[0-2])-(?:0[1-9]|[12][0-9]|3[01])$/;

  function cycleFormat(node, raw, info) {
    var decimals = parseDecimals(node);
    var multiply = parseMultiply(node);
    var text;
    if (multiply !== null) {
      var scaled = multiplyText(raw, multiply, decimals);
      text = scaled !== null ? scaled : formatFieldValue(raw, decimals);
    } else {
      text = formatFieldValue(raw, decimals);
    }
    var unit = parseUnit(node);
    if (!unit && info && info.attributes && info.attributes.unit_of_measurement) {
      unit = info.attributes.unit_of_measurement;
    }
    if (typeof unit === "string" && unit) {
      text = text + " " + unit;
    }
    return text;
  }

  function clearCycleDelta(panel) {
    panel.forecastDelta.textContent = "";
    panel.forecastDelta.className = "castellan-cycle-delta";
    panel.forecastRow.className = "castellan-cycle-row castellan-cycle-forecast";
  }

  function setCycleLoading(panel) {
    panel.rows.current.textContent = "Loading...";
    panel.rows.previous.textContent = "Loading...";
    panel.rows.forecast.textContent = "Loading...";
    clearCycleDelta(panel);
    panel.note.textContent = "";
  }

  function showCycleUnavailable(panel) {
    panel.rows.current.textContent = "Unavailable";
    panel.rows.previous.textContent = "Unavailable";
    panel.rows.forecast.textContent = "Unavailable";
    clearCycleDelta(panel);
    panel.note.textContent = "Period total is not available.";
  }

  function renderCycle(panel, data) {
    if (!data || typeof data !== "object" || Array.isArray(data)) {
      showCycleUnavailable(panel);
      return;
    }
    var current = numericValue(data.current);
    if (current === null) {
      showCycleUnavailable(panel);
      return;
    }
    var previous = numericValue(data.previous);
    var prediction = numericValue(data.prediction);
    var info = entities[panel.entityId];
    panel.rows.current.textContent = cycleFormat(panel.node, current, info);
    panel.rows.previous.textContent = previous === null ? "Unavailable" : cycleFormat(panel.node, previous, info);
    panel.rows.forecast.textContent = prediction === null ? "Unavailable" : cycleFormat(panel.node, prediction, info);
    var delta = previous !== null && prediction !== null && previous > 0
      ? (prediction - previous) / previous * 100
      : null;
    if (delta !== null && isFinite(delta)) {
      var percent = Math.round(Math.abs(delta));
      var direction = prediction > previous ? "up" : prediction < previous ? "down" : "";
      var sign = percent === 0 ? "" : delta > 0 ? "+" : "-";
      panel.forecastDelta.textContent = sign + percent + " %";
      panel.forecastDelta.className = "castellan-cycle-delta" + (direction ? " castellan-cycle-" + direction : "");
      panel.forecastRow.className = "castellan-cycle-row castellan-cycle-forecast" + (direction ? " castellan-cycle-" + direction : "");
    } else {
      clearCycleDelta(panel);
    }
    panel.note.textContent = "";
  }

  function cycleSource(info) {
    return info && typeof info.site_id === "string" ? info.site_id : "";
  }

  function startCycleRequest(panel) {
    panel.withheld = false;
    if (CYCLE_START_RE.test(panel.cycleStart)) {
      setCycleLoading(panel);
      requestCycle(panel);
    } else {
      showCycleUnavailable(panel);
    }
  }

  function requestCycle(panel) {
    if (panel.withheld || !CYCLE_START_RE.test(panel.cycleStart)) {
      return;
    }
    if (!port) {
      showCycleUnavailable(panel);
      return;
    }
    var requestId = makeRequestId();
    panel.requestId = requestId;
    cyclePending[requestId] = { panel: panel, generation: panel.generation };
    port.postMessage({
      type: "castellan:cycle",
      request_id: requestId,
      entity_id: panel.entityId,
      cycle_start: panel.cycleStart,
      site_id: panel.source || cycleSource(entities[panel.entityId])
    });
  }

  function buildCycleRow(box, label, className) {
    var row = addPart(box, "div", "castellan-cycle-row " + className);
    addPart(row, "span", "castellan-cycle-label").textContent = label;
    var value = addPart(row, "span", "castellan-cycle-value");
    value.textContent = "Loading...";
    return { row: row, value: value };
  }

  function buildCyclePanel(node, entityId) {
    var box = addPart(node, "div", "castellan-cycle");
    var current = buildCycleRow(box, node.getAttribute("data-castellan-label-current") || "Current period", "castellan-cycle-current");
    var previous = buildCycleRow(box, node.getAttribute("data-castellan-label-previous") || "Previous period", "castellan-cycle-previous");
    var forecast = buildCycleRow(box, node.getAttribute("data-castellan-label-forecast") || "Forecast", "castellan-cycle-forecast");
    var delta = addPart(forecast.row, "span", "castellan-cycle-delta");
    var panel = {
      node: node,
      entityId: entityId,
      cycleStart: String(node.getAttribute("data-castellan-cycle-start") || "").trim(),
      rows: { current: current.value, previous: previous.value, forecast: forecast.value },
      forecastRow: forecast.row,
      forecastDelta: delta,
      note: addPart(node, "span", "castellan-note"),
      source: null,
      generation: 0,
      withheld: false
    };
    if (!CYCLE_START_RE.test(panel.cycleStart)) {
      showCycleUnavailable(panel);
      return panel;
    }
    setInterval(function () {
      if (box.offsetParent !== null && !panel.withheld) {
        requestCycle(panel);
      }
    }, 900000);
    return panel;
  }

  var SLIDER_ACTIONS = { light: "set_brightness", climate: "set_temperature" };

  // Only the runtime's own sliders send values; author markup cannot.
  function addSlider(node, parts, entityId) {
    var domain = entityId.slice(entityId.indexOf(":") + 1).split(".")[0];
    var action = SLIDER_ACTIONS[domain];
    if (!action) {
      return;
    }
    var input = document.createElement("input");
    input.setAttribute("type", "range");
    input.className = "castellan-slider";
    input.disabled = true;
    node.appendChild(input);
    parts.slider = input;
    parts.sliderDomain = domain;
    var timer = null;
    input.addEventListener("input", function () {
      parts.editing = true;
      parts.value.textContent = input.value + (domain === "light" ? " %" : "\u00b0");
    });
    input.addEventListener("change", function () {
      // Keyboard steps fire one change each; send only where it settles.
      clearTimeout(timer);
      timer = setTimeout(function () {
        parts.editing = false;
        var info = entities[entityId];
        if (!port || !info || !info.can_control) {
          return;
        }
        var requestId = makeRequestId();
        pending[requestId] = { node: input, entityId: entityId };
        setMessage(entityId, "Sending action...");
        port.postMessage({ type: "castellan:action", request_id: requestId, entity_id: entityId, action: action, value: Number(input.value) });
      }, 400);
    });
  }

  function renderSlider(node, parts, info, status) {
    var attributes = (info && info.attributes) || {};
    var light = parts.sliderDomain === "light";
    var low = 1;
    var high = 100;
    var value = null;
    if (light) {
      var brightness = numericValue(attributes.brightness);
      value = info && info.state === "on" && brightness !== null ? Math.max(1, Math.round(brightness / 2.55)) : null;
    } else {
      // Mirrors the server's limits; the server decides.
      var fahrenheit = numericValue(attributes.min_temp) > 35 || numericValue(attributes.temperature) > 45;
      low = Math.max(fahrenheit ? 41 : 5, numericValue(attributes.min_temp) || 0);
      high = Math.min(fahrenheit ? 86 : 30, numericValue(attributes.max_temp) || 1000);
      // Range inputs step from `min`, so both ends must be half degrees.
      low = Math.ceil(low * 2) / 2;
      high = Math.floor(high * 2) / 2;
      value = numericValue(attributes.temperature);
    }
    var usable = !!(info && info.can_control) && status === "" && (light || value !== null);
    parts.slider.disabled = !usable;
    parts.slider.setAttribute("min", String(low));
    parts.slider.setAttribute("max", String(high));
    parts.slider.setAttribute("step", light ? "1" : "0.5");
    parts.slider.setAttribute("aria-label", parts.label.textContent);
    if (parts.editing) {
      return;
    }
    parts.slider.value = String(value === null ? low : value);
    var current = numericValue(attributes.current_temperature);
    parts.value.textContent = status === "unavailable"
      ? "Unavailable"
      : light
        ? (value === null ? "Off" : value + " %")
        : (value === null ? "No target" : value + "\u00b0") + (current === null ? "" : " (now " + current + "\u00b0)");
  }

  // Widgets are built only from text and fixed elements; author strings never
  // become markup.
  function buildWidgets() {
    var nodes = document.querySelectorAll("[data-castellan-widget]");
    for (var i = 0; i < nodes.length; i += 1) {
      var node = nodes[i];
      var kind = node.getAttribute("data-castellan-widget");
      var label = node.getAttribute("data-castellan-label");
      if (kind === "card") {
        if (label) {
          buildCard(node, label);
        }
        continue;
      }
      var entityId = String(node.getAttribute("data-castellan-entity") || "");
      if ((kind !== "tile" && kind !== "toggle" && kind !== "gauge" && kind !== "history" && kind !== "slider" && kind !== "cycle") || !ENTITY_RE.test(entityId)) {
        continue;
      }
      node.textContent = "";
      if (kind === "cycle") {
        node.castellanParts = { kind: "cycle", cycle: buildCyclePanel(node, entityId) };
        continue;
      }
      var parts = { kind: kind, label: addPart(node, "span", "castellan-label") };
      if (kind === "toggle" && TOGGLE_DOMAINS.test(entityId)) {
        parts.button = addPart(node, "button", "castellan-button");
        parts.button.setAttribute("type", "button");
        parts.button.setAttribute("data-castellan-entity", entityId);
        parts.button.setAttribute("data-castellan-action", "toggle");
      } else {
        parts.value = addPart(node, "span", "castellan-value");
      }
      if (kind === "gauge") {
        var bar = addPart(node, "div", "castellan-bar");
        bar.setAttribute("aria-hidden", "true");
        parts.fill = addPart(bar, "span", "castellan-fill");
      }
      if (kind === "slider") {
        addSlider(node, parts, entityId);
      }
      parts.note = addPart(node, "span", "castellan-note");
      if (parts.button || parts.slider) {
        addPart(node, "span", "castellan-note").setAttribute("data-castellan-message-for", entityId);
      }
      if (kind === "history") {
        buildHistoryPanel(node, entityId);
      } else if (kind !== "toggle" && kind !== "slider" && node.getAttribute("data-castellan-history") !== "off") {
        addHistoryToggle(node, entityId);
      }
      node.castellanParts = parts;
    }
  }

  function renderWidget(node, info, status) {
    var parts = node.castellanParts;
    if (!parts) {
      return;
    }
    if (parts.kind === "cycle") {
      var cyclePanel = parts.cycle;
      if (!cyclePanel) {
        return;
      }
      if (status === "unavailable" || !info) {
        cyclePanel.source = null;
        if (!cyclePanel.withheld) {
          cyclePanel.withheld = true;
          cyclePanel.generation += 1;
          cyclePanel.requestId = "";
          showCycleUnavailable(cyclePanel);
        }
        return;
      }
      var source = cycleSource(info);
      if (cyclePanel.withheld) {
        cyclePanel.source = source;
        startCycleRequest(cyclePanel);
        return;
      }
      if (cyclePanel.source === null) {
        cyclePanel.source = source;
        startCycleRequest(cyclePanel);
        return;
      }
      if (cyclePanel.source !== source) {
        cyclePanel.source = source;
        cyclePanel.generation += 1;
        cyclePanel.requestId = "";
        cyclePanel.withheld = true;
        showCycleUnavailable(cyclePanel);
        startCycleRequest(cyclePanel);
      }
      return;
    }
    var label = node.getAttribute("data-castellan-label") ||
      (info && info.friendly_name) || node.getAttribute("data-castellan-entity");
    parts.label.textContent = String(label);
    var field = node.getAttribute("data-castellan-field");
    var decimals = parseDecimals(node);
    var stateField = !field || field === "state";
    var readout = (parts.kind === "tile" || parts.kind === "gauge") && stateField;
    var multiply = readout ? parseMultiply(node) : null;
    var raw = info ? getField(info, field, null) : "";
    var text;
    if (status === "unavailable") {
      text = "Unavailable";
    } else if (multiply !== null) {
      var scaled = multiplyText(info ? info.state : null, multiply, decimals);
      text = scaled !== null ? scaled : getField(info, field, decimals);
    } else {
      text = getField(info, field, decimals);
    }
    var unitOverride = readout ? parseUnit(node) : "";
    var unit = info && info.attributes && (!field || (readout && (multiply !== null || unitOverride)))
      ? info.attributes.unit_of_measurement
      : "";
    if (unitOverride) {
      unit = unitOverride;
    }
    if (status !== "unavailable" && typeof unit === "string" && unit) {
      var energy = (parts.kind === "tile" || parts.kind === "gauge") && !field && multiply === null && !unitOverride
        ? energyText(info.state, unit)
        : null;
      text = energy !== null ? energy : text + " " + unit;
    }
    if (parts.button) {
      var on = !!info && info.state === "on";
      parts.button.textContent = status === "unavailable" ? "Unavailable" : (on ? "On" : info.state === "off" ? "Off" : text);
      parts.button.setAttribute("aria-pressed", on ? "true" : "false");
      parts.button.setAttribute("aria-label", String(label) + ": " + parts.button.textContent);
    } else {
      parts.value.textContent = text;
    }
    if (parts.fill) {
      var min = numericValue(node.getAttribute("data-castellan-min"));
      var max = numericValue(node.getAttribute("data-castellan-max"));
      min = min === null ? 0 : min;
      max = max === null ? 100 : max;
      var value = numericValue(raw);
      var share = value === null || max <= min ? 0 : Math.min(1, Math.max(0, (value - min) / (max - min)));
      parts.fill.style.width = Math.round(share * 1000) / 10 + "%";
    }
    if (parts.slider) {
      renderSlider(node, parts, info, status);
    }
    parts.note.textContent = NOTES[status] || "";
  }

  function applyLists() {
    each('[data-castellan-widget="list"]', function (node) {
      var label = node.getAttribute("data-castellan-label");
      var list = lists[node.getAttribute("data-castellan-list")];
      node.textContent = "";
      if (label) {
        addPart(node, "div", "castellan-title").textContent = label + (list ? " (" + list.total + ")" : "");
      }
      mark(node, "data-castellan-status", list && !connected ? "disconnected" : list && list.offline ? "offline" : "");
      if (!list) {
        addPart(node, "span", "castellan-note").textContent = "This list is not configured correctly.";
        return;
      }
      var rows = addPart(node, "ul", "castellan-list");
      list.items.forEach(function (item) {
        var row = addPart(rows, "li", "");
        addPart(row, "span", "").textContent = formatValue(item.name);
        var unitText = item.unit ? formatValue(item.unit) : "";
        var energy = unitText ? energyText(item.state, unitText) : null;
        addPart(row, "strong", "").textContent = " " + (energy !== null
          ? energy
          : formatValue(item.state) + (unitText ? " " + unitText : ""));
      });
      var note = [];
      if (!list.items.length) {
        note.push("None");
      }
      if (list.total > list.items.length) {
        note.push("and " + (list.total - list.items.length) + " more");
      }
      if (list.offline) {
        note.push("A site is offline, so the list may be incomplete");
      }
      if (!connected) {
        note.push("No connection \u00b7 last known values");
      }
      addPart(node, "span", "castellan-note").textContent = note.join(" \u00b7 ");
    });
  }

  function apply() {
    applyConditions();
    applyLists();
    var nodes = document.querySelectorAll("[data-castellan-entity]");
    for (var i = 0; i < nodes.length; i += 1) {
      var node = nodes[i];
      var entityId = String(node.getAttribute("data-castellan-entity") || "");
      var info = entities[entityId];
      if (node.getAttribute("data-castellan-widget") === "cycle") {
        var cycleStatus = statusOf(info);
        mark(node, "data-castellan-status", cycleStatus);
        mark(node, "data-castellan-alert", "");
        renderWidget(node, info, cycleStatus);
        continue;
      }
      var isAction = node.hasAttribute("data-castellan-action");
      if (isAction) {
        var allowed = !!(info && info.can_control);
        var action = String(node.getAttribute("data-castellan-action") || "");
        if (!ACTIONS[action]) {
          allowed = false;
        }
        if ("disabled" in node) {
          node.disabled = !allowed;
        }
        node.setAttribute("aria-disabled", allowed ? "false" : "true");
        if (!allowed) {
          node.setAttribute("title", "Your role does not allow controlling this entity.");
        } else if (node.getAttribute("title") === "Your role does not allow controlling this entity.") {
          node.removeAttribute("title");
        }
        continue;
      }
      var status = statusOf(info);
      mark(node, "data-castellan-status", status);
      mark(node, "data-castellan-alert", status !== "unavailable" && isAlert(node, info) ? "true" : "");
      if (node.hasAttribute("data-castellan-widget")) {
        renderWidget(node, info, status);
        continue;
      }
      var field = String(node.getAttribute("data-castellan-field") || "state");
      var decimals = parseDecimals(node);
      var isState = field === "state";
      var multiply = isState ? parseMultiply(node) : null;
      var unitOverride = isState ? parseUnit(node) : "";
      var text = info ? getField(info, field, decimals) : "Unavailable";
      if (info && multiply !== null) {
        var scaled = multiplyText(info.state, multiply, decimals);
        if (scaled !== null) {
          text = scaled;
        }
      }
      if (info && unitOverride && status !== "unavailable") {
        text = text + " " + unitOverride;
      }
      if (node.textContent !== text) {
        node.textContent = text;
      }
    }
  }

  function makeRequestId() {
    var bytes = new Uint8Array(16);
    if (window.crypto && typeof window.crypto.getRandomValues === "function") {
      window.crypto.getRandomValues(bytes);
    } else {
      for (var i = 0; i < bytes.length; i += 1) {
        bytes[i] = Math.floor(Math.random() * 256);
      }
    }
    var out = "";
    for (var j = 0; j < bytes.length; j += 1) {
      var hex = bytes[j].toString(16);
      out += hex.length < 2 ? "0" + hex : hex;
    }
    return out;
  }

  function clearPending(requestId) {
    var entry = pending[requestId];
    if (!entry) {
      return null;
    }
    delete pending[requestId];
    if (entry.node) {
      entry.node.removeAttribute("aria-busy");
    }
    return entry;
  }

  function mergeEntity(entityId, data) {
    var current = entities[entityId] && typeof entities[entityId] === "object" ? entities[entityId] : {};
    var next = {
      site_id: typeof current.site_id === "string" ? current.site_id : "",
      state: current.state,
      attributes: current.attributes && typeof current.attributes === "object" ? current.attributes : {},
      friendly_name: current.friendly_name,
      last_updated: current.last_updated,
      can_control: !!current.can_control,
      live: !!current.live
    };
    if (data.state !== undefined) {
      next.state = data.state;
    }
    if (data.attributes && typeof data.attributes === "object" && !Array.isArray(data.attributes)) {
      next.attributes = data.attributes;
    }
    if (typeof data.can_control === "boolean") {
      next.can_control = data.can_control;
    }
    if (data.read_back === true) {
      next.live = true;
    }
    entities[entityId] = next;
    return next;
  }

  function onPortMessage(data) {
    if (!data || typeof data !== "object") {
      return;
    }
    if (data.type === "castellan:update") {
      if (!data.entities || typeof data.entities !== "object" || Array.isArray(data.entities)) {
        return;
      }
      entities = sanitizeEntities(data.entities);
      lists = sanitizeEntries(data.lists);
      connected = true;
      apply();
      return;
    }
    if (data.type === "castellan:connection") {
      connected = data.ok === true;
      apply();
      return;
    }
    if (data.type === "castellan:history-result") {
      var panel = historyPending[data.request_id];
      delete historyPending[data.request_id];
      if (!panel || panel.requestId !== data.request_id) {
        return;
      }
      var history = data.data;
      if (data.ok === true && history && (Array.isArray(history.values) || Array.isArray(history.segments))) {
        drawChart(panel, history);
      } else {
        panel.chart.textContent = "History is not available.";
      }
      return;
    }
    if (data.type === "castellan:cycle-result") {
      var entry = cyclePending[data.request_id];
      delete cyclePending[data.request_id];
      var cyclePanel = entry && entry.panel;
      if (!cyclePanel || cyclePanel.withheld || entry.generation !== cyclePanel.generation || cyclePanel.requestId !== data.request_id) {
        return;
      }
      if (data.ok === true && data.data && typeof data.data === "object" && !Array.isArray(data.data)) {
        renderCycle(cyclePanel, data.data);
      } else {
        showCycleUnavailable(cyclePanel);
      }
      return;
    }
    if (data.type === "castellan:action-result") {
      var requestId = typeof data.request_id === "string" ? data.request_id : "";
      var entry = REQUEST_RE.test(requestId) ? clearPending(requestId) : null;
      var entityId = typeof data.entity_id === "string" ? data.entity_id : "";
      if (!ENTITY_RE.test(entityId)) {
        return;
      }
      if (entry && entry.entityId !== entityId) {
        return;
      }
      if (data.ok === true) {
        var next = mergeEntity(entityId, data);
        apply();
        var finalMessage = typeof data.message === "string" && data.message
          ? data.message
          : "Observed state: " + formatValue(next.state);
        setMessage(entityId, finalMessage);
      } else {
        var message = typeof data.message === "string" && data.message
          ? data.message
          : "Action failed.";
        apply();
        setMessage(entityId, message);
      }
    }
  }

  function connect() {
    if (!channel || !window.parent || window.parent === window) {
      return;
    }
    if (typeof MessageChannel !== "function") {
      return;
    }
    var mc;
    try {
      mc = new MessageChannel();
    } catch (err) {
      return;
    }
    port = mc.port2;
    port.onmessage = function (event) {
      onPortMessage(event.data);
    };
    if (typeof port.start === "function") {
      port.start();
    }
    try {
      window.parent.postMessage({ type: "castellan:hello", channel: channel }, "*", [mc.port1]);
    } catch (err) {
      port = null;
    }
  }

  document.addEventListener("click", function (event) {
    var origin = event.target;
    while (origin && origin.nodeType === 1) {
      if (origin.getAttribute("data-castellan-widget") === "cycle" ||
          /(^| )castellan-cycle(-| |$)/.test(origin.getAttribute("class") || "")) {
        event.preventDefault();
        return;
      }
      origin = origin.parentNode;
    }
    var target = event.target;
    while (target && target.nodeType === 1 && !target.hasAttribute("data-castellan-action")) {
      // Using a tab, slider, History button or cycle widget must not fire an enclosing action.
      var targetClass = target.getAttribute("class") || "";
      if (target.hasAttribute("data-castellan-toggle-section") ||
          target.getAttribute("data-castellan-widget") === "cycle" ||
          /(^| )castellan-(tab|title|more|history|slider)( |$)/.test(targetClass) ||
          /(^| )castellan-cycle(-| |$)/.test(targetClass)) {
        return;
      }
      target = target.parentNode;
    }
    if (!target || target.nodeType !== 1 || !target.hasAttribute("data-castellan-action")) {
      return;
    }
    event.preventDefault();
    var entityId = String(target.getAttribute("data-castellan-entity") || "");
    var action = String(target.getAttribute("data-castellan-action") || "");
    var info = entities[entityId];
    if (!info || !info.can_control || !ACTIONS[action]) {
      setMessage(entityId, "Your role does not allow controlling this entity.");
      return;
    }
    if (!port) {
      setMessage(entityId, "This dashboard is not connected to Castellan.");
      return;
    }
    if (target.getAttribute("aria-busy") === "true") {
      return;
    }
    var requestId = makeRequestId();
    target.setAttribute("aria-busy", "true");
    pending[requestId] = { node: target, entityId: entityId };
    setMessage(entityId, "Sending action...");
    try {
      port.postMessage({
        type: "castellan:action",
        request_id: requestId,
        entity_id: entityId,
        action: action
      });
    } catch (err) {
      clearPending(requestId);
      setMessage(entityId, "Could not send action.");
    }
  });

  connect();

  function start() {
    buildWidgets();
    buildSections();
    buildTabs();
    apply();
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", start);
  } else {
    start();
  }
})();
