/* Castellan camera access settings and still viewer. Source-available, All Rights Reserved (see LICENSE). */
(function () {
  "use strict";

  const SNAPSHOT_INTERVAL_MS = 3000;
  const TICK_INTERVAL_MS = 500;
  const MAX_BACKOFF_MS = 30000;
  const KIND_LABELS = {
    adult: "Adult",
    child: "Child",
    guest: "Guest"
  };

  let hooks = null;
  let initialized = false;
  let sessionGen = 0;
  let recheckSeq = 0;
  let snapshotBackoff = {};
  // Camera writes still on their way to the server, per camera. It outlives the
  // cards (and resets), so a late write can never land behind a newer one.
  const pendingWrites = {};

  const permitted = {
    cameras: [],
    loaded: false,
    requestId: 0
  };

  let pageActive = false;
  let pageGen = 0;
  let tickTimer = null;
  const tiles = {};

  const settings = {
    generation: 0,
    cards: {},
    activeUsers: [],
    usersById: {},
    sharedAccountNames: new Set(),
    sharedCameraNames: new Set()
  };

  function byId(id) {
    return document.getElementById(id);
  }

  function el(tag, props) {
    const node = document.createElement(tag);
    if (props) {
      Object.keys(props).forEach(function (key) {
        const value = props[key];
        if (value === null || value === undefined || value === false) {
          return;
        }
        if (key === "text") {
          node.textContent = String(value);
        } else if (key === "class") {
          node.className = String(value);
        } else if (key === "value") {
          node.value = String(value);
        } else if (key === "disabled" || key === "hidden" || key === "checked") {
          node[key] = Boolean(value);
        } else {
          node.setAttribute(key, String(value));
        }
      });
    }
    for (let i = 2; i < arguments.length; i += 1) {
      const child = arguments[i];
      if (child === null || child === undefined) {
        continue;
      }
      if (typeof child === "string" || typeof child === "number") {
        node.appendChild(document.createTextNode(String(child)));
      } else {
        node.appendChild(child);
      }
    }
    return node;
  }

  function clearNode(node) {
    if (node) {
      node.textContent = "";
    }
  }

  function cameraKey(siteId, entityId) {
    return String(siteId) + "\u0000" + String(entityId);
  }

  function errorMessage(err) {
    if (err && err.message) {
      return String(err.message);
    }
    return "Request failed.";
  }

  function kindSuffix(user) {
    if (user && user.kind === "child") {
      return " (child)";
    }
    if (user && user.kind === "guest") {
      return " (guest)";
    }
    return "";
  }

  function inactiveSuffix(user) {
    const parts = [];
    if (user && user.kind === "child") {
      parts.push("child");
    } else if (user && user.kind === "guest") {
      parts.push("guest");
    }
    parts.push("inactive");
    return " (" + parts.join(", ") + ")";
  }

  function baseAccountName(user) {
    const display = user && user.display_name ? String(user.display_name) : "";
    if (display) {
      return display;
    }
    return user && user.username ? String(user.username) : "Account";
  }

  // Names two entries share, ignoring case and surrounding space.
  function sharedNames(items, nameOf) {
    const seen = {};
    const shared = new Set();
    items.forEach(function (item) {
      const key = nameOf(item).trim().toLowerCase();
      if (seen[key]) {
        shared.add(key);
      }
      seen[key] = true;
    });
    return shared;
  }

  // Accounts that would otherwise look the same also show their username.
  function accountName(user) {
    const name = baseAccountName(user);
    if (settings.sharedAccountNames.has(name.trim().toLowerCase())) {
      return name + " (@" + String(user.username) + ")";
    }
    return name;
  }

  function cameraTitle(camera) {
    return String(camera.name || "Camera") + "\u0000" + String(camera.site_name || "");
  }

  function reportActionError(err) {
    if (!hooks || typeof hooks.handleError !== "function") {
      return;
    }
    try {
      const result = hooks.handleError(err);
      if (result && typeof result.catch === "function") {
        result.catch(function () {});
      }
    } catch (ignored) {
      // Error reporting must never break camera UI cleanup.
    }
  }

  function handleCameraAuthError(err) {
    if (!err || (err.status !== 401 && err.status !== 403)) {
      return false;
    }
    recheckSeq += 1;
    clearCameraContent();
    reportActionError(err);
    return true;
  }

  function hideCamerasNav() {
    const nav = byId("nav-cameras");
    if (nav) {
      nav.hidden = true;
    }
  }

  function updateNavVisibility() {
    const nav = byId("nav-cameras");
    if (!nav) {
      return;
    }
    nav.hidden = !(permitted.loaded && permitted.cameras.length > 0);
  }

  function isPermitted() {
    return !!(permitted.loaded && permitted.cameras.length > 0);
  }

  // --- camera page pictures ------------------------------------------------

  function revokeTileUrl(tile) {
    if (tile && tile.objectUrl) {
      try {
        URL.revokeObjectURL(tile.objectUrl);
      } catch (ignored) {
        // The URL may already be revoked by the browser.
      }
      tile.objectUrl = null;
    }
  }

  function clearTilePicture(tile) {
    if (!tile) {
      return;
    }
    revokeTileUrl(tile);
    if (tile.img) {
      tile.img.removeAttribute("src");
      tile.img.hidden = true;
    }
    tile.hasPicture = false;
    tile.updatedAt = 0;
  }

  function abortTile(tile) {
    if (!tile) {
      return;
    }
    if (tile.controller) {
      try {
        tile.controller.abort();
      } catch (ignored) {
        // AbortController may already have completed.
      }
      tile.controller = null;
    }
    tile.inFlight = false;
  }

  function removeTile(tile) {
    if (!tile) {
      return;
    }
    tile.removed = true;
    abortTile(tile);
    clearTilePicture(tile);
    if (tile.el && tile.el.parentNode) {
      tile.el.parentNode.removeChild(tile.el);
    }
    if (tiles[tile.key] === tile) {
      delete tiles[tile.key];
    }
  }

  function stopPage(clearDom) {
    pageGen += 1;
    if (tickTimer !== null) {
      clearInterval(tickTimer);
      tickTimer = null;
    }
    Object.keys(tiles).forEach(function (key) {
      removeTile(tiles[key]);
    });
    if (clearDom) {
      const grid = byId("cameras-grid");
      if (grid) {
        clearNode(grid);
      }
      const empty = byId("cameras-page-empty");
      if (empty) {
        empty.hidden = true;
      }
    }
  }

  function backoffDelay(failures) {
    const exponent = Math.max(1, Math.min(failures, 4));
    return Math.min(MAX_BACKOFF_MS, SNAPSHOT_INTERVAL_MS * Math.pow(2, exponent));
  }

  function resetSnapshotBackoff() {
    snapshotBackoff = {};
  }

  function recordSnapshotFailure(tile) {
    const previous = snapshotBackoff[tile.key];
    const failures = (previous && typeof previous.failures === "number" ? previous.failures : 0) + 1;
    const nextAllowedAt = Date.now() + backoffDelay(failures);
    snapshotBackoff[tile.key] = {
      failures: failures,
      nextAllowedAt: nextAllowedAt
    };
    tile.failures = failures;
    tile.nextAllowedAt = nextAllowedAt;
  }

  function handleImageError(tile) {
    if (!tile || tile.removed || !tile.img || !tile.objectUrl) {
      return;
    }
    clearTilePicture(tile);
    recordSnapshotFailure(tile);
    if (tile.statusEl) {
      tile.statusEl.textContent = "Picture unavailable";
    }
  }

  function createTile(camera) {
    const key = cameraKey(camera.site_id, camera.entity_id);
    const backoff = snapshotBackoff[key] || null;
    const waiting = !!(backoff && backoff.nextAllowedAt > Date.now());
    const tile = {
      key: key,
      camera: camera,
      snapshotUrl: camera.snapshot_url,
      removed: false,
      inFlight: false,
      controller: null,
      objectUrl: null,
      hasPicture: false,
      updatedAt: 0,
      failures: backoff ? backoff.failures : 0,
      nextAllowedAt: backoff ? backoff.nextAllowedAt : 0,
      img: null,
      nameEl: null,
      statusEl: null,
      el: null
    };
    const name = camera.name || "Camera";
    const img = el("img", {
      class: "camera-still",
      alt: name + " still",
      hidden: true
    });
    img.addEventListener("error", function () {
      handleImageError(tile);
    });
    const nameEl = el("h3", { class: "camera-tile-name" }, name);
    const statusEl = el("p", {
      class: "camera-tile-status"
    }, waiting ? "Picture unavailable" : "Loading picture\u2026");
    const caption = el("figcaption", { class: "camera-tile-caption" }, nameEl, statusEl);
    const media = el("div", { class: "camera-tile-media" }, img);
    tile.img = img;
    tile.nameEl = nameEl;
    tile.statusEl = statusEl;
    tile.el = el("figure", { class: "camera-tile" }, media, caption);
    return tile;
  }

  function fetchSnapshot(tile) {
    if (!tile || tile.removed || tile.inFlight || !pageActive || document.hidden) {
      return;
    }
    const gen = pageGen;
    const controller = new AbortController();
    tile.inFlight = true;
    tile.controller = controller;
    fetch(tile.snapshotUrl, {
      method: "GET",
      credentials: "same-origin",
      cache: "no-store",
      signal: controller.signal
    }).then(function (response) {
      if (tile.removed || gen !== pageGen || !pageActive || document.hidden) {
        return null;
      }
      if (response.status === 401 || response.status === 404) {
        recordSnapshotFailure(tile);
        removeTile(tile);
        refreshPermitted();
        return null;
      }
      if (!response.ok) {
        const error = new Error("Snapshot request failed (" + response.status + ").");
        error.status = response.status;
        throw error;
      }
      return response.blob();
    }).then(function (blob) {
      if (!blob || tile.removed || gen !== pageGen || !pageActive || document.hidden) {
        return;
      }
      if (blob.type && blob.type.indexOf("image/") !== 0) {
        throw new Error("Unexpected snapshot format.");
      }
      const objectUrl = URL.createObjectURL(blob);
      if (tile.removed || gen !== pageGen || !pageActive || document.hidden) {
        URL.revokeObjectURL(objectUrl);
        return;
      }
      const previous = tile.objectUrl;
      tile.objectUrl = objectUrl;
      tile.img.src = objectUrl;
      tile.img.hidden = false;
      tile.hasPicture = true;
      tile.updatedAt = Date.now();
      delete snapshotBackoff[tile.key];
      tile.failures = 0;
      tile.nextAllowedAt = Date.now() + SNAPSHOT_INTERVAL_MS;
      if (tile.statusEl) {
        tile.statusEl.textContent = "Updated 0 s ago";
      }
      if (previous && previous !== objectUrl) {
        try {
          URL.revokeObjectURL(previous);
        } catch (ignored) {
          // The old URL may already be revoked.
        }
      }
    }).catch(function (err) {
      if (tile.removed || gen !== pageGen || !pageActive || document.hidden) {
        return;
      }
      if (err && err.name === "AbortError") {
        return;
      }
      clearTilePicture(tile);
      recordSnapshotFailure(tile);
      if (tile.statusEl) {
        tile.statusEl.textContent = "Picture unavailable";
      }
    }).finally(function () {
      if (tile.controller === controller) {
        tile.controller = null;
        tile.inFlight = false;
      }
    });
  }

  function tick() {
    if (!pageActive || document.hidden) {
      return;
    }
    const now = Date.now();
    Object.keys(tiles).forEach(function (key) {
      const tile = tiles[key];
      if (!tile || tile.removed) {
        return;
      }
      if (tile.hasPicture && tile.updatedAt && tile.statusEl) {
        const age = Math.max(0, Math.floor((now - tile.updatedAt) / 1000));
        tile.statusEl.textContent = "Updated " + age + " s ago";
      }
      if (!tile.inFlight && now >= tile.nextAllowedAt) {
        fetchSnapshot(tile);
      }
    });
  }

  function startPage() {
    if (!pageActive || document.hidden) {
      return;
    }
    if (tickTimer !== null) {
      clearInterval(tickTimer);
      tickTimer = null;
    }
    tickTimer = setInterval(tick, TICK_INTERVAL_MS);
    tick();
  }

  function syncTiles() {
    if (!pageActive) {
      return;
    }
    const grid = byId("cameras-grid");
    if (!grid) {
      return;
    }
    const empty = byId("cameras-page-empty");
    if (empty) {
      empty.hidden = permitted.cameras.length > 0;
    }
    const desired = {};
    permitted.cameras.forEach(function (camera) {
      const key = cameraKey(camera.site_id, camera.entity_id);
      desired[key] = true;
      let tile = tiles[key];
      if (tile) {
        tile.camera = camera;
        tile.snapshotUrl = camera.snapshot_url;
        const name = camera.name || "Camera";
        if (tile.nameEl) {
          tile.nameEl.textContent = name;
        }
        if (tile.img) {
          tile.img.alt = name + " still";
        }
      } else {
        tile = createTile(camera);
        tiles[key] = tile;
        grid.appendChild(tile.el);
      }
    });
    Object.keys(tiles).forEach(function (key) {
      if (!desired[key]) {
        removeTile(tiles[key]);
      }
    });
  }

  async function refreshPermitted() {
    if (!hooks) {
      return;
    }
    const gen = sessionGen;
    const requestId = ++permitted.requestId;
    try {
      const data = await hooks.api("/api/v1/cameras/permitted");
      if (gen !== sessionGen || requestId !== permitted.requestId) {
        return;
      }
      if (!data || !Array.isArray(data.cameras)) {
        throw new Error("Unexpected response from server.");
      }
      permitted.cameras = data.cameras;
      permitted.loaded = true;
      updateNavVisibility();
      if (pageActive) {
        if (permitted.cameras.length === 0) {
          pageActive = false;
          stopPage(true);
          if (hooks.onNoCameras) {
            hooks.onNoCameras();
          }
        } else {
          syncTiles();
          if (!document.hidden) {
            startPage();
          }
        }
      }
    } catch (err) {
      if (gen !== sessionGen || requestId !== permitted.requestId) {
        return;
      }
      if (handleCameraAuthError(err)) {
        return;
      }
      permitted.cameras = [];
      permitted.loaded = true;
      updateNavVisibility();
      if (pageActive) {
        pageActive = false;
        stopPage(true);
        if (hooks.onNoCameras) {
          hooks.onNoCameras();
        }
      }
      if (hooks.notify) {
        hooks.notify("Could not refresh camera access: " + errorMessage(err), "error");
      }
    }
  }

  // --- admin camera settings ----------------------------------------------

  function effectiveStateFromCamera(camera, usersById) {
    const outdoor = !!camera.outdoor;
    const selected = new Set();
    const rawIds = Array.isArray(camera.selected_user_ids) ? camera.selected_user_ids : [];
    rawIds.forEach(function (rawId) {
      const id = String(rawId);
      const user = usersById[id];
      if (!user) {
        return;
      }
      if (user.is_active && !outdoor && user.kind !== "adult") {
        return;
      }
      selected.add(id);
    });
    return { outdoor: outdoor, selected: selected };
  }

  function rawStateFromCamera(camera) {
    const seen = {};
    const ids = [];
    const rawIds = Array.isArray(camera.selected_user_ids) ? camera.selected_user_ids : [];
    rawIds.forEach(function (rawId) {
      const id = String(rawId);
      if (!seen[id]) {
        seen[id] = true;
        ids.push(id);
      }
    });
    ids.sort();
    return { outdoor: !!camera.outdoor, ids: ids };
  }

  function buildRequestBody(card) {
    const ids = [];
    card.draftSelected.forEach(function (rawId) {
      const id = String(rawId);
      const user = card.usersById[id];
      if (!user) {
        return;
      }
      if (user.is_active && !card.draftOutdoor && user.kind !== "adult") {
        return;
      }
      ids.push(id);
    });
    ids.sort();
    return {
      outdoor: !!card.draftOutdoor,
      selected_user_ids: ids
    };
  }

  function sameState(state, outdoor, selected) {
    if (!!state.outdoor !== !!outdoor) {
      return false;
    }
    if (state.selected.size !== selected.size) {
      return false;
    }
    let equal = true;
    state.selected.forEach(function (id) {
      if (!selected.has(id)) {
        equal = false;
      }
    });
    return equal;
  }

  function sameRawBody(raw, body) {
    if (!!raw.outdoor !== !!body.outdoor) {
      return false;
    }
    const left = raw.ids.slice().sort();
    const right = body.selected_user_ids.slice().sort();
    if (left.length !== right.length) {
      return false;
    }
    for (let i = 0; i < left.length; i += 1) {
      if (left[i] !== right[i]) {
        return false;
      }
    }
    return true;
  }

  function describeRawBody(raw, card) {
    const mode = raw.outdoor ? "Outdoor" : "Indoor";
    let visible = 0;
    let inactive = 0;
    raw.ids.forEach(function (id) {
      const user = card && card.usersById ? card.usersById[id] : null;
      if (!user) {
        return;
      }
      if (!user.is_active) {
        inactive += 1;
        return;
      }
      if (!raw.outdoor && user.kind !== "adult") {
        return;
      }
      visible += 1;
    });
    let audience = visible === 0 ? "Nobody can see it yet" : visible + " can see it";
    if (inactive > 0) {
      audience += " (" + inactive + " inactive selected)";
    }
    return mode + "; " + audience;
  }

  function setCardError(card, message) {
    if (!card || !card.errorEl) {
      return;
    }
    card.errorEl.textContent = message || "";
    card.errorEl.hidden = !message;
  }

  function setCardStatus(card, message) {
    if (!card || !card.statusEl) {
      return;
    }
    card.statusEl.textContent = message || "";
  }

  function updateCardSummary(card) {
    if (!card || !card.summaryEl) {
      return;
    }
    let count = 0;
    card.draftSelected.forEach(function (id) {
      const user = card.usersById[id];
      if (!user || !user.is_active) {
        return;
      }
      if (!card.draftOutdoor && user.kind !== "adult") {
        return;
      }
      count += 1;
    });
    card.summaryEl.textContent = count === 0 ? "Nobody can see it yet" : count + " can see it";
  }

  // Stored child/guest selections on an indoor camera (the account kind changed
  // after it was selected) cannot be kept by a save: say so before it happens.
  function staleSelections(row, usersById) {
    if (row.outdoor) {
      return [];
    }
    const ids = Array.isArray(row.selected_user_ids) ? row.selected_user_ids : [];
    return ids.map(String).filter(function (id) {
      const user = usersById[id];
      return !!(user && user.is_active && user.kind !== "adult");
    });
  }

  function updateStaleNotice(card) {
    const names = card.staleIds.filter(function (id) {
      return !card.draftSelected.has(id);
    }).map(function (id) {
      return accountName(card.usersById[id]) + kindSuffix(card.usersById[id]);
    });
    card.noticeEl.hidden = names.length === 0;
    card.noticeEl.textContent = names.length === 0 ? "" :
      "Saving removes the stored selection of " + names.join(", ") +
      ". Child and guest accounts cannot see indoor cameras.";
    card.saveButton.textContent = names.length === 0 ? "Save" : "Remove and save";
  }

  function syncCardControls(card) {
    card.modeButtons.indoor.setAttribute("aria-pressed", card.draftOutdoor ? "false" : "true");
    card.modeButtons.outdoor.setAttribute("aria-pressed", card.draftOutdoor ? "true" : "false");
    card.chips.forEach(function (entry) {
      if (entry.inactive) {
        const selectedInactive = card.draftSelected.has(entry.id);
        entry.button.disabled = false;
        entry.button.setAttribute("aria-pressed", selectedInactive ? "true" : "false");
        entry.reason.hidden = true;
        return;
      }
      const disallowed = !card.draftOutdoor && (entry.user.kind === "child" || entry.user.kind === "guest");
      if (disallowed) {
        card.draftSelected.delete(entry.id);
      }
      const selected = !disallowed && card.draftSelected.has(entry.id);
      entry.button.disabled = disallowed;
      entry.button.setAttribute("aria-pressed", selected ? "true" : "false");
      if (disallowed) {
        entry.reason.hidden = false;
        entry.button.setAttribute("title", entry.reasonText);
      } else {
        entry.reason.hidden = true;
        entry.button.removeAttribute("title");
      }
    });
    updateCardSummary(card);
    updateStaleNotice(card);
  }

  function markCardEdited(card) {
    if (!card.serverStateKnown && card.inFlight === 0) {
      setCardStatus(card, "Not verified");
      return;
    }
    setCardError(card, "");
    if (card.inFlight > 0) {
      setCardStatus(card, "Unsaved changes");
      return;
    }
    if (card.serverStateKnown && sameState(card.serverState, card.draftOutdoor, card.draftSelected)) {
      setCardStatus(card, card.confirmedMessage || "");
    } else {
      setCardStatus(card, "Unsaved changes");
    }
  }

  // After a write whose card has since been replaced, show what the server
  // holds now.
  function reloadVisibleSettings() {
    const ui = getCameraUiState();
    if (ui && ui.loggedIn && ui.isAdmin && ui.activePage === "settings" &&
        ui.settingsTab === "cameras" && !document.hidden) {
      loadSettings();
    }
  }

  function sendSave(card) {
    if (!card || card.removed || !hooks || pendingWrites[card.key]) {
      return;
    }
    pendingWrites[card.key] = true;
    card.saveButton.disabled = true;
    card.latestSaveSeq += 1;
    const seq = card.latestSaveSeq;
    const body = buildRequestBody(card);
    card.confirmedMessage = "";
    const outcome = { ok: false, body: body, error: "", status: 0 };
    card.outcomes[seq] = outcome;
    card.inFlight += 1;
    card.reconcileToken += 1;
    setCardStatus(card, "Saving\u2026");
    setCardError(card, "");
    const path = "/api/v1/sites/" + encodeURIComponent(String(card.camera.site_id)) +
      "/cameras/" + encodeURIComponent(String(card.camera.entity_id));
    hooks.api(path, { method: "PUT", body: body }).then(function () {
      outcome.ok = true;
    }).catch(function (err) {
      outcome.ok = false;
      outcome.error = errorMessage(err);
      outcome.status = err && err.status ? err.status : 0;
      if (outcome.status === 401 || outcome.status === 403) {
        handleCameraAuthError(err);
      }
    }).then(function () {
      card.inFlight -= 1;
      delete pendingWrites[card.key];
      if (outcome.status === 401 || outcome.status === 403) {
        return;
      }
      if (card.removed || card.generation !== settings.generation) {
        reloadVisibleSettings();
        return;
      }
      card.saveButton.disabled = false;
      if (card.inFlight > 0) {
        return;
      }
      reconcileCard(card);
    });
  }

  async function reconcileCard(card) {
    if (!card || card.removed || card.generation !== settings.generation || !hooks) {
      return;
    }
    const token = ++card.reconcileToken;
    const latestOutcome = card.outcomes[card.latestSaveSeq] || null;
    let data;
    try {
      data = await hooks.api("/api/v1/cameras");
    } catch (err) {
      if (card.removed || card.generation !== settings.generation || token !== card.reconcileToken || card.inFlight > 0) {
        return;
      }
      if (handleCameraAuthError(err)) {
        return;
      }
      card.serverStateKnown = false;
      card.confirmedMessage = "";
      setCardStatus(card, "Not verified");
      if (latestOutcome && !latestOutcome.ok) {
        setCardError(card, "Save failed: " + latestOutcome.error);
      } else {
        setCardError(card, "Could not verify saved camera settings: " + errorMessage(err));
      }
      return;
    }
    if (card.removed || card.generation !== settings.generation || token !== card.reconcileToken || card.inFlight > 0) {
      return;
    }
    if (!data || !Array.isArray(data.cameras)) {
      card.serverStateKnown = false;
      card.confirmedMessage = "";
      setCardStatus(card, "Not verified");
      setCardError(card, "Could not verify saved camera settings: unexpected response from server.");
      return;
    }
    let row = null;
    data.cameras.forEach(function (candidate) {
      if (!row && candidate && cameraKey(candidate.site_id, candidate.entity_id) === card.key) {
        row = candidate;
      }
    });
    if (!row) {
      card.serverStateKnown = false;
      card.confirmedMessage = "";
      setCardStatus(card, "Not verified");
      setCardError(card, "Could not verify saved camera settings: camera is no longer in the server inventory.");
      return;
    }
    card.serverStateKnown = true;
    const raw = rawStateFromCamera(row);
    card.serverState = effectiveStateFromCamera(row, card.usersById);
    card.staleIds = staleSelections(row, card.usersById);
    updateStaleNotice(card);
    const currentBody = buildRequestBody(card);
    function showServerState() {
      card.draftOutdoor = card.serverState.outdoor;
      card.draftSelected = new Set(card.serverState.selected);
      syncCardControls(card);
    }
    if (latestOutcome && !latestOutcome.ok) {
      showServerState();
      card.confirmedMessage = "";
      setCardStatus(card, "Not saved");
      setCardError(card, "Save failed: " + latestOutcome.error);
      return;
    }
    if (!latestOutcome) {
      showServerState();
      setCardStatus(card, "Not saved");
      setCardError(card, "Save could not be verified.");
      return;
    }
    if (sameRawBody(raw, currentBody)) {
      card.confirmedMessage = "Saved. Server shows: " + describeRawBody(raw, card) + ".";
      setCardError(card, "");
      setCardStatus(card, card.confirmedMessage);
      if (hooks.notify) {
        hooks.notify("Camera access saved and verified by read-back.", "success");
      }
      refreshPermitted();
      return;
    }
    showServerState();
    card.confirmedMessage = "";
    setCardStatus(card, "Not saved");
    setCardError(
      card,
      "Save was not confirmed by the server. The card now shows the server's actual state: " +
        describeRawBody(raw, card) + ". Choose accounts and press Save again."
    );
  }

  function resetSettings() {
    settings.generation += 1;
    Object.keys(settings.cards).forEach(function (key) {
      const card = settings.cards[key];
      if (card) {
        card.removed = true;
      }
    });
    settings.cards = {};
    settings.activeUsers = [];
    settings.usersById = {};
    clearNode(byId("cameras-settings-list"));
  }

  function renderCameraCard(parent, camera, activeUsers, usersById, gen) {
    const name = camera.name || "Camera";
    const serverState = effectiveStateFromCamera(camera, usersById);
    const card = {
      generation: gen,
      camera: camera,
      key: cameraKey(camera.site_id, camera.entity_id),
      activeUsers: activeUsers,
      usersById: usersById,
      draftOutdoor: serverState.outdoor,
      draftSelected: new Set(serverState.selected),
      serverState: {
        outdoor: serverState.outdoor,
        selected: new Set(serverState.selected)
      },
      serverStateKnown: true,
      staleIds: staleSelections(camera, usersById),
      noticeEl: null,
      latestSaveSeq: 0,
      outcomes: {},
      inFlight: 0,
      reconcileToken: 0,
      removed: false,
      confirmedMessage: "",
      chips: [],
      modeButtons: {},
      el: null,
      summaryEl: null,
      statusEl: null,
      errorEl: null
    };

    const li = el("li", { class: "card camera-settings-card" });
    li.appendChild(el("h3", null, name));
    li.appendChild(el("p", { class: "meta" }, "Site: " + (camera.site_name ? String(camera.site_name) : "Unknown site")));
    // Cameras with the same name on the same site need their ID to be told apart.
    if (settings.sharedCameraNames.has(cameraTitle(camera).trim().toLowerCase())) {
      li.appendChild(el("p", { class: "meta" }, "ID: " + String(camera.entity_id)));
    }

    const modeLabel = el("p", { class: "camera-field-label" }, "Camera location");
    const modeGroup = el("div", {
      class: "camera-mode-group",
      role: "group",
      "aria-label": "Camera location for " + name
    });
    const indoorButton = el("button", { type: "button", class: "camera-mode-btn" }, "Indoor");
    const outdoorButton = el("button", { type: "button", class: "camera-mode-btn" }, "Outdoor");
    card.modeButtons.indoor = indoorButton;
    card.modeButtons.outdoor = outdoorButton;
    indoorButton.addEventListener("click", function () {
      if (card.removed || !card.draftOutdoor) {
        return;
      }
      card.draftOutdoor = false;
      syncCardControls(card);
      markCardEdited(card);
    });
    outdoorButton.addEventListener("click", function () {
      if (card.removed || card.draftOutdoor) {
        return;
      }
      card.draftOutdoor = true;
      syncCardControls(card);
      markCardEdited(card);
    });
    modeGroup.appendChild(indoorButton);
    modeGroup.appendChild(outdoorButton);

    const accountsLabel = el("p", { class: "camera-field-label" }, "Who can see it");
    const chipRow = el("div", { class: "camera-chip-row" });
    if (!activeUsers.length) {
      chipRow.appendChild(el("p", { class: "status" }, "No active accounts to select."));
    }
    activeUsers.forEach(function (user) {
      const id = String(user.id);
      const label = accountName(user) + kindSuffix(user);
      const disallowedKind = user.kind === "child" || user.kind === "guest";
      let reasonText = "";
      if (user.kind === "child") {
        reasonText = "Child accounts cannot see indoor cameras.";
      } else if (user.kind === "guest") {
        reasonText = "Guest accounts cannot see indoor cameras.";
      }
      const button = el("button", {
        type: "button",
        class: "chip-toggle",
        "aria-pressed": "false"
      }, label);
      const reason = el("span", { class: "chip-reason" }, reasonText);
      if (!disallowedKind) {
        reason.hidden = true;
      }
      const wrap = el("div", { class: "account-chip-wrap" }, button, reason);
      button.addEventListener("click", function () {
        if (card.removed || button.disabled) {
          return;
        }
        if (card.draftSelected.has(id)) {
          card.draftSelected.delete(id);
        } else {
          card.draftSelected.add(id);
        }
        syncCardControls(card);
        markCardEdited(card);
      });
      chipRow.appendChild(wrap);
      card.chips.push({
        user: user,
        id: id,
        button: button,
        reason: reason,
        reasonText: reasonText,
        inactive: false
      });
    });

    const inactiveSelected = [];
    const seenInactive = {};
    const storedIds = Array.isArray(camera.selected_user_ids) ? camera.selected_user_ids : [];
    storedIds.forEach(function (rawId) {
      const id = String(rawId);
      if (seenInactive[id]) {
        return;
      }
      const user = usersById[id];
      if (!user || user.is_active) {
        return;
      }
      seenInactive[id] = true;
      inactiveSelected.push(user);
    });
    inactiveSelected.sort(function (a, b) {
      return accountName(a).toLowerCase().localeCompare(accountName(b).toLowerCase());
    });
    inactiveSelected.forEach(function (user) {
      const id = String(user.id);
      const label = accountName(user) + inactiveSuffix(user);
      const button = el("button", {
        type: "button",
        class: "chip-toggle chip-inactive",
        "aria-pressed": "false",
        title: "Inactive account; press to remove this stored selection"
      }, label);
      const reason = el("span", { class: "chip-reason", hidden: true });
      const wrap = el("div", { class: "account-chip-wrap" }, button, reason);
      button.addEventListener("click", function () {
        if (card.removed) {
          return;
        }
        if (card.draftSelected.has(id)) {
          card.draftSelected.delete(id);
        } else {
          card.draftSelected.add(id);
        }
        syncCardControls(card);
        markCardEdited(card);
      });
      chipRow.appendChild(wrap);
      card.chips.push({
        user: user,
        id: id,
        button: button,
        reason: reason,
        reasonText: "",
        inactive: true
      });
    });

    const summary = el("p", { class: "camera-summary", "aria-live": "polite" });
    const saveButton = el("button", { type: "button", class: "btn primary camera-save-btn" }, "Save");
    saveButton.addEventListener("click", function () {
      sendSave(card);
    });
    const statusEl = el("p", { class: "camera-save-status", role: "status", "aria-live": "polite" });
    const errorEl = el("p", { class: "form-error camera-save-error", role: "alert", hidden: true });
    const saveRow = el("div", { class: "actions camera-save-row" }, saveButton, statusEl);

    li.appendChild(modeLabel);
    li.appendChild(modeGroup);
    li.appendChild(accountsLabel);
    li.appendChild(chipRow);
    const noticeEl = el("p", { class: "camera-stale-notice", role: "note", hidden: true });
    li.appendChild(summary);
    li.appendChild(noticeEl);
    li.appendChild(saveRow);
    li.appendChild(errorEl);

    card.el = li;
    card.summaryEl = summary;
    card.statusEl = statusEl;
    card.errorEl = errorEl;
    card.saveButton = saveButton;
    card.noticeEl = noticeEl;
    if (pendingWrites[card.key]) {
      saveButton.disabled = true;
      statusEl.textContent = "An earlier save is still in progress\u2026";
    }
    settings.cards[card.key] = card;
    parent.appendChild(li);
    syncCardControls(card);
  }

  async function loadSettings() {
    if (!hooks) {
      return;
    }
    const gen = ++settings.generation;
    Object.keys(settings.cards).forEach(function (key) {
      const card = settings.cards[key];
      if (card) {
        card.removed = true;
      }
    });
    settings.cards = {};
    settings.activeUsers = [];
    settings.usersById = {};
    const container = byId("cameras-settings-list");
    if (!container) {
      return;
    }
    clearNode(container);
    container.appendChild(el("p", { class: "status" }, "Loading cameras\u2026"));
    try {
      const results = await Promise.all([
        hooks.api("/api/v1/cameras"),
        hooks.fetchAll("/api/v1/users", "users")
      ]);
      if (gen !== settings.generation) {
        return;
      }
      const cameraData = results[0];
      const users = results[1];
      if (!cameraData || !Array.isArray(cameraData.cameras)) {
        throw new Error("Unexpected response from server.");
      }
      const allUsers = Array.isArray(users) ? users : [];
      const activeUsers = allUsers.filter(function (user) {
        return user && user.is_active;
      });
      const usersById = {};
      allUsers.forEach(function (user) {
        if (user) {
          usersById[String(user.id)] = user;
        }
      });
      settings.activeUsers = activeUsers;
      settings.usersById = usersById;
      const cameras = cameraData.cameras;
      settings.sharedAccountNames = sharedNames(allUsers.filter(Boolean), baseAccountName);
      settings.sharedCameraNames = sharedNames(cameras, cameraTitle);
      clearNode(container);
      if (!cameras.length) {
        container.appendChild(el("p", { class: "status" }, "No cameras found. Run a site sync to load cameras."));
        return;
      }
      const ul = el("ul", { class: "card-list" });
      cameras.forEach(function (camera) {
        if (gen !== settings.generation) {
          return;
        }
        renderCameraCard(ul, camera, activeUsers, usersById, gen);
      });
      if (gen !== settings.generation) {
        return;
      }
      container.appendChild(ul);
    } catch (err) {
      if (gen !== settings.generation) {
        return;
      }
      if (handleCameraAuthError(err)) {
        return;
      }
      clearNode(container);
      container.appendChild(el("p", { class: "status is-error" }, "Could not load cameras: " + errorMessage(err)));
    }
  }

  // --- lifecycle -----------------------------------------------------------

  function getCameraUiState() {
    if (hooks && typeof hooks.getUiState === "function") {
      return hooks.getUiState();
    }
    return null;
  }

  function clearPermittedCache() {
    permitted.requestId += 1;
    permitted.cameras = [];
    permitted.loaded = false;
    hideCamerasNav();
  }

  function clearCameraContent() {
    pageActive = false;
    stopPage(true);
    resetSettings();
    clearPermittedCache();
  }

  async function recheckOnVisible() {
    if (!initialized || !hooks) {
      return;
    }
    const seq = ++recheckSeq;
    clearCameraContent();
    const uiBefore = getCameraUiState();
    if (!uiBefore || !uiBefore.loggedIn) {
      return;
    }
    if (typeof hooks.revalidateSession !== "function") {
      return;
    }
    let result = null;
    try {
      result = await hooks.revalidateSession();
    } catch (err) {
      if (seq !== recheckSeq) {
        return;
      }
      if (hooks.notify) {
        hooks.notify("Could not verify camera access: " + errorMessage(err), "error");
      }
      return;
    }
    if (seq !== recheckSeq || !result) {
      return;
    }
    if (result.userChanged) {
      return;
    }
    const ui = getCameraUiState();
    if (!ui || !ui.loggedIn) {
      return;
    }
    pageActive = ui.activePage === "cameras";
    refreshPermitted();
    if (ui.activePage === "settings" && ui.settingsTab === "cameras" && ui.isAdmin) {
      loadSettings();
    }
  }

  function resetAll() {
    sessionGen += 1;
    recheckSeq += 1;
    resetSnapshotBackoff();
    clearCameraContent();
  }

  function onEnterApp() {
    if (!initialized) {
      return;
    }
    resetAll();
    refreshPermitted();
  }

  function onLogoutStarted() {
    sessionGen += 1;
    recheckSeq += 1;
    resetSnapshotBackoff();
    clearCameraContent();
  }

  function onPageChange(page) {
    recheckSeq += 1;
    if (page !== "cameras") {
      pageActive = false;
      stopPage(true);
      return;
    }
    if (!hooks) {
      return;
    }
    pageActive = true;
    stopPage(true);
    clearPermittedCache();
    if (!document.hidden) {
      refreshPermitted();
    }
  }

  function init(apiHooks) {
    hooks = apiHooks || {};
    if (initialized) {
      return;
    }
    initialized = true;
    document.addEventListener("visibilitychange", function () {
      if (!initialized) {
        return;
      }
      if (document.hidden) {
        recheckSeq += 1;
        clearCameraContent();
      } else {
        recheckOnVisible();
      }
    });
    window.addEventListener("pageshow", function () {
      if (!initialized) {
        return;
      }
      const ui = getCameraUiState();
      if (ui && ui.loggedIn) {
        recheckOnVisible();
      }
    });
    window.addEventListener("pagehide", function () {
      if (!initialized) {
        return;
      }
      recheckSeq += 1;
      clearCameraContent();
    });
  }

  window.CastellanCameras = {
    init: init,
    onEnterApp: onEnterApp,
    onLogoutStarted: onLogoutStarted,
    resetAll: resetAll,
    onPageChange: onPageChange,
    loadSettings: loadSettings,
    refreshPermitted: refreshPermitted,
    isPermitted: isPermitted
  };
})();
