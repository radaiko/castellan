/* Castellan built-in admin UI. Source-available, All Rights Reserved (see LICENSE). */
(function () {
  "use strict";

  const PAGE_SIZE = 100;
  const OPTION_PAGE_SIZE = 500;
  const MAX_OPTION_PAGES = 50;
  const DASHBOARD_LIVE_INTERVAL_MS = 10000;
  const PRIMARY_PAGES = ["dashboards", "cameras", "settings"];
  const SETTINGS_TABS = ["sites", "dashboards", "buckets", "users", "cameras", "tokens", "account"];
  const MOBILE_QUERY = "(max-width: 900px)";
  const SAFE_PROPERTIES = {
    class: true,
    id: true,
    type: true,
    value: true,
    placeholder: true,
    title: true,
    role: true,
    name: true,
    for: true,
    maxlength: true,
    minlength: true,
    pattern: true,
    autocomplete: true,
    spellcheck: true,
    required: true,
    tabindex: true,
    checked: true,
    disabled: true,
    hidden: true,
    selected: true,
    readOnly: true
  };
  const SAFE_ATTRIBUTE_PREFIXES = ["aria-", "data-"];

  const state = {
    user: null,
    activePage: "dashboards",
    settingsTab: "sites",
    sidebarCollapsed: false,
    drawerOpen: false,
    selectedDashboardId: null,
    selectedSiteId: null,
    selectedSiteName: "",
    selectedGroupId: null,
    selectedGroupName: "",
    buckets: [],
    bucketUsers: [],
    bucketGroups: [],
    dashboardLiveTimer: null,
    dashboardLiveInFlight: false,
    dashboardLiveFailures: 0,
    dashboardHistoryQueue: [],
    dashboardHistoryBusy: false,
    dashboardCycleQueue: [],
    dashboardCycleBusy: false,
    dashboardLiveGeneration: 0,
    dashboardLiveSnapshot: "",
    dashboardChannel: "",
    dashboardPort: null,
    dashboardActionBusy: false,
    dashboardOriginal: null,
    dashboardEditGeneration: 0,
    deviceListGeneration: 0,
    listGenerations: {
      dashboards: 0,
      dashboardTree: 0,
      sites: 0,
      devices: 0,
      buckets: 0,
      users: 0,
      groups: 0,
      tokens: 0,
      groupMembers: 0
    },
    offsets: {
      dashboards: 0,
      sites: 0,
      devices: 0,
      buckets: 0,
      users: 0,
      groups: 0,
      tokens: 0
    },
    deviceFilters: {
      q: "",
      area_id: "",
      floor_id: "",
      bucket_id: ""
    },
    deviceFilterDebounce: null,
    deviceFilterOptionsSiteId: null,
    tokenUsers: []
  };

  function byId(id) {
    return document.getElementById(id);
  }

  function cameraUi() {
    return window.CastellanCameras || null;
  }

  function isAdmin() {
    return !!(state.user && state.user.is_admin);
  }

  function isMobileLayout() {
    if (typeof window.matchMedia === "function") {
      return !!window.matchMedia(MOBILE_QUERY).matches;
    }
    return window.innerWidth <= 900;
  }

  function clearNode(node) {
    if (node) {
      node.textContent = "";
      node.classList.remove("is-loaded");
      if (node.hasAttribute("aria-busy")) {
        node.setAttribute("aria-busy", "false");
      }
    }
  }

  function assertSafeProperty(key) {
    if (typeof key !== "string" || !key) {
      throw new Error("Unsafe attribute is not allowed");
    }
    const lower = key.toLowerCase();
    if (lower.indexOf("on") === 0 || lower === "style") {
      throw new Error("Unsafe attribute is not allowed");
    }
    if (SAFE_PROPERTIES[key] || SAFE_PROPERTIES[lower]) {
      return;
    }
    for (let i = 0; i < SAFE_ATTRIBUTE_PREFIXES.length; i += 1) {
      if (lower.indexOf(SAFE_ATTRIBUTE_PREFIXES[i]) === 0) {
        return;
      }
    }
    throw new Error("Unsafe attribute is not allowed");
  }

  function make(tag, props) {
    const node = document.createElement(tag);
    if (props) {
      Object.keys(props).forEach(function (key) {
        const value = props[key];
        if (value === null || value === undefined || value === false) {
          return;
        }
        if (key !== "text") {
          assertSafeProperty(key);
        }
        if (key === "text") {
          node.textContent = String(value);
        } else if (key === "class") {
          node.className = String(value);
        } else if (key === "value") {
          node.value = String(value);
        } else if (key === "checked" || key === "disabled" || key === "hidden" || key === "selected" || key === "readOnly") {
          node[key] = Boolean(value);
        } else if (value === true) {
          node.setAttribute(key, "");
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

  function makeButton(label, className, handler, props) {
    const buttonProps = Object.assign({ type: "button", class: className || "btn" }, props || {});
    const button = make("button", buttonProps, label);
    button.addEventListener("click", handler);
    return button;
  }

  function announce(message) {
    const region = byId("action-status");
    if (region) {
      region.textContent = message || "";
    }
  }

  function dismissToast(toast) {
    if (!toast || toast.classList.contains("is-leaving")) {
      return;
    }
    if (toast._dismissTimer) {
      clearTimeout(toast._dismissTimer);
      toast._dismissTimer = null;
    }
    toast.classList.add("is-leaving");
    setTimeout(function () {
      if (toast.parentNode) {
        toast.parentNode.removeChild(toast);
      }
    }, 200);
  }

  function clearNotification(options) {
    const opts = options || {};
    const clearAll = !!opts.all;
    const region = byId("toast-region");
    if (region) {
      Array.prototype.slice.call(region.children).forEach(function (toast) {
        if (!clearAll && toast.classList.contains("is-error")) {
          return;
        }
        if (toast._dismissTimer) {
          clearTimeout(toast._dismissTimer);
          toast._dismissTimer = null;
        }
        if (toast.parentNode) {
          toast.parentNode.removeChild(toast);
        }
      });
    }
    if (clearAll) {
      announce("");
    }
    const status = byId("copy-status");
    if (status) {
      status.textContent = "";
    }
  }

  function clearAllNotifications() {
    clearNotification({ all: true });
  }

  function notify(message, kind) {
    const region = byId("toast-region");
    if (!region) {
      return;
    }
    const type = kind === "error" ? "error" : (kind === "success" ? "success" : "info");
    while (region.children.length >= 4) {
      let oldest = null;
      for (let i = 0; i < region.children.length; i += 1) {
        if (!region.children[i].classList.contains("is-error")) {
          oldest = region.children[i];
          break;
        }
      }
      if (!oldest) {
        oldest = region.firstElementChild;
      }
      if (!oldest) {
        break;
      }
      if (oldest._dismissTimer) {
        clearTimeout(oldest._dismissTimer);
      }
      region.removeChild(oldest);
    }
    const toast = make("div", {
      class: "toast is-" + type,
      role: type === "error" ? "alert" : "status"
    });
    const icon = make("span", { class: "toast-icon", "aria-hidden": "true" });
    if (type === "success") {
      icon.appendChild(make("span", { class: "toast-check" }));
    } else {
      icon.appendChild(make("span", { class: "toast-glyph" }, type === "error" ? "!" : "i"));
    }
    toast.appendChild(icon);
    toast.appendChild(make("span", { class: "toast-message" }, message));
    const close = make("button", {
      type: "button",
      class: "toast-close",
      "aria-label": "Dismiss notification"
    }, "\u00d7");
    close.addEventListener("click", function () {
      dismissToast(toast);
    });
    toast.appendChild(close);
    region.appendChild(toast);
    if (type !== "error") {
      let remaining = type === "success" ? 4200 : 5200;
      let startedAt = 0;
      toast._hovered = false;
      toast._focused = false;
      toast._pressed = false;
      const schedule = function () {
        startedAt = Date.now();
        toast._dismissTimer = setTimeout(function () {
          toast._dismissTimer = null;
          dismissToast(toast);
        }, remaining);
      };
      const pause = function () {
        if (!toast._dismissTimer) {
          return;
        }
        clearTimeout(toast._dismissTimer);
        toast._dismissTimer = null;
        remaining = Math.max(1200, remaining - (Date.now() - startedAt));
      };
      const shouldPause = function () {
        return toast._hovered || toast._focused || toast._pressed;
      };
      const resume = function () {
        if (!shouldPause() && !toast._dismissTimer && toast.parentNode && !toast.classList.contains("is-leaving")) {
          schedule();
        }
      };
      toast.addEventListener("pointerenter", function (event) {
        if (event.pointerType === "touch") {
          return;
        }
        toast._hovered = true;
        pause();
      });
      toast.addEventListener("pointerleave", function () {
        toast._hovered = false;
        resume();
      });
      toast.addEventListener("pointerdown", function () {
        toast._pressed = true;
        pause();
      });
      const endPress = function () {
        if (!toast._pressed) {
          return;
        }
        toast._pressed = false;
        resume();
      };
      toast.addEventListener("pointerup", endPress);
      toast.addEventListener("pointercancel", endPress);
      toast.addEventListener("focusin", function () {
        toast._focused = true;
        pause();
      });
      toast.addEventListener("focusout", function (event) {
        const next = event.relatedTarget;
        toast._focused = !!(next && toast.contains(next));
        resume();
      });
      schedule();
    }
  }

  function showFormError(errorId, message) {
    const node = byId(errorId);
    if (!node) {
      if (message) {
        notify(message, "error");
      }
      return;
    }
    node.textContent = message || "";
    node.hidden = !message;
  }

  function clearFormError(errorId) {
    showFormError(errorId, "");
  }

  function clearAllFormErrors() {
    [
      "dashboard-error", "site-error", "bucket-error", "user-error", "group-error",
      "token-error", "password-error", "add-member-error", "login-error", "setup-error"
    ].forEach(function (id) {
      clearFormError(id);
    });
  }

  function buttonLabelNode(button) {
    return button ? button.querySelector(".hold-label, .btn-label") : null;
  }

  function beginBusy(button, busyLabel) {
    if (!button || button.dataset.busy === "1") {
      return false;
    }
    const labelNode = buttonLabelNode(button);
    const original = labelNode ? labelNode.textContent : button.textContent;
    button.dataset.busy = "1";
    button.dataset.wasDisabled = button.disabled ? "1" : "0";
    button.dataset.originalLabel = original;
    const originalAria = button.getAttribute("aria-label");
    button.dataset.hadAriaLabel = originalAria === null ? "0" : "1";
    if (originalAria !== null) {
      button.dataset.originalAriaLabel = originalAria;
    }
    button.classList.add("is-busy");
    button.disabled = true;
    button.setAttribute("aria-busy", "true");
    const next = (busyLabel || original) + "\u2026";
    if (labelNode) {
      labelNode.textContent = next;
    } else {
      button.textContent = next;
    }
    button.setAttribute("aria-label", next);
    return true;
  }

  function endBusy(button) {
    if (!button || button.dataset.busy !== "1") {
      return;
    }
    const labelNode = buttonLabelNode(button);
    const original = button.dataset.originalLabel;
    if (original !== undefined) {
      if (labelNode) {
        labelNode.textContent = original;
      } else {
        button.textContent = original;
      }
      delete button.dataset.originalLabel;
    }
    if (button.dataset.hadAriaLabel === "1") {
      button.setAttribute("aria-label", button.dataset.originalAriaLabel || "");
    } else {
      button.removeAttribute("aria-label");
    }
    delete button.dataset.hadAriaLabel;
    delete button.dataset.originalAriaLabel;
    button.classList.remove("is-busy");
    button.removeAttribute("aria-busy");
    if (button.dataset.wasDisabled !== "1") {
      button.disabled = false;
    }
    delete button.dataset.busy;
    delete button.dataset.wasDisabled;
  }

  let confirmDialogState = null;

  function closeConfirmDialog(restoreFocus) {
    const dialog = confirmDialogState;
    if (!dialog) {
      return;
    }
    confirmDialogState = null;
    if (dialog.keyHandler) {
      document.removeEventListener("keydown", dialog.keyHandler, true);
    }
    if (dialog.overlay && dialog.overlay.parentNode) {
      dialog.overlay.parentNode.removeChild(dialog.overlay);
    }
    if (restoreFocus !== false && dialog.returnFocus && dialog.returnFocus.isConnected) {
      if (typeof dialog.returnFocus.focus === "function") {
        try {
          dialog.returnFocus.focus({ preventScroll: true });
        } catch (err) {
          dialog.returnFocus.focus();
        }
      }
    }
  }

  function requestAccessibleConfirm(title, message, actionLabel, onApprove) {
    closeConfirmDialog(false);
    const returnFocus = document.activeElement;
    const overlay = make("div", { class: "confirm-overlay" });
    const dialog = make("div", {
      class: "confirm-dialog",
      role: "dialog",
      "aria-modal": "true",
      "aria-labelledby": "confirm-dialog-title",
      "aria-describedby": "confirm-dialog-description"
    });
    dialog.appendChild(make("h2", { id: "confirm-dialog-title" }, title));
    dialog.appendChild(make("p", { id: "confirm-dialog-description" }, message));
    const actions = make("div", { class: "actions" });
    const cancelButton = make("button", { type: "button", class: "btn" }, "Cancel");
    const approveButton = make("button", { type: "button", class: "btn danger" }, actionLabel || "Confirm");
    cancelButton.addEventListener("click", function () {
      closeConfirmDialog();
    });
    approveButton.addEventListener("click", function () {
      closeConfirmDialog(false);
      onApprove();
    });
    actions.appendChild(cancelButton);
    actions.appendChild(approveButton);
    dialog.appendChild(actions);
    overlay.appendChild(dialog);
    overlay.addEventListener("click", function (event) {
      if (event.target === overlay) {
        closeConfirmDialog();
      }
    });
    const keyHandler = function (event) {
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        closeConfirmDialog();
        return;
      }
      if (event.key === "Tab") {
        const focusable = [cancelButton, approveButton];
        const idx = focusable.indexOf(document.activeElement);
        if (event.shiftKey) {
          if (idx <= 0) {
            event.preventDefault();
            approveButton.focus();
          }
        } else if (idx === focusable.length - 1 || idx === -1) {
          event.preventDefault();
          cancelButton.focus();
        }
      }
    };
    document.addEventListener("keydown", keyHandler, true);
    document.body.appendChild(overlay);
    confirmDialogState = { overlay: overlay, keyHandler: keyHandler, returnFocus: returnFocus };
    cancelButton.focus();
  }

  const activeHoldCancels = new Set();
  let holdGlobalListenersBound = false;

  function cancelAllActiveHolds(announceCancel) {
    Array.from(activeHoldCancels).forEach(function (cancelFn) {
      try {
        cancelFn(announceCancel);
      } catch (err) {
        // Ignore cancellation cleanup errors.
      }
    });
  }

  function bindHoldGlobalListeners() {
    if (holdGlobalListenersBound) {
      return;
    }
    holdGlobalListenersBound = true;
    document.addEventListener("keydown", function (event) {
      if (event.key !== "Escape" || activeHoldCancels.size === 0) {
        return;
      }
      event.preventDefault();
      cancelAllActiveHolds(true);
    }, true);
    window.addEventListener("blur", function () {
      cancelAllActiveHolds(true);
    });
    window.addEventListener("pagehide", function () {
      cancelAllActiveHolds(false);
    });
    document.addEventListener("visibilitychange", function () {
      if (document.hidden) {
        cancelAllActiveHolds(true);
      }
    });
  }

  const HOLD_MS = 720;

  function attachHoldBehavior(button, defaultLabel, onConfirm, options) {
    bindHoldGlobalListeners();
    const opts = options || {};
    const ariaLabel = opts.ariaLabel || defaultLabel;
    let labelNode = buttonLabelNode(button);
    if (!labelNode) {
      labelNode = make("span", { class: "hold-label" }, defaultLabel);
      button.appendChild(make("span", { class: "hold-fill", "aria-hidden": "true" }));
      button.appendChild(labelNode);
    }
    button.classList.add("hold-btn");
    const initialAriaLabel = button.getAttribute("aria-label") || ariaLabel;
    if (!button.hasAttribute("aria-label")) {
      button.setAttribute("aria-label", initialAriaLabel);
    }
    let timer = null;
    let holding = false;
    let activePointerId = null;
    let clickSuppressed = false;
    let clickResetTimer = null;
    const clearTimer = function () {
      if (timer) {
        clearTimeout(timer);
        timer = null;
      }
    };
    const clearClickSoon = function () {
      if (clickResetTimer) {
        clearTimeout(clickResetTimer);
      }
      clickResetTimer = setTimeout(function () {
        clickResetTimer = null;
        clickSuppressed = false;
      }, 0);
    };
    const releasePointerCapture = function () {
      const id = activePointerId;
      activePointerId = null;
      if (id === null || id === undefined) {
        return;
      }
      if (typeof button.releasePointerCapture === "function") {
        try {
          if (!button.hasPointerCapture || button.hasPointerCapture(id)) {
            button.releasePointerCapture(id);
          }
        } catch (err) {
          // Capture may already be released.
        }
      }
    };
    const fire = function () {
      if (!button.isConnected || button.disabled || button.dataset.busy === "1") {
        return false;
      }
      if (!beginBusy(button, opts.busyLabel || "Working")) {
        return false;
      }
      announce("Confirmed. Working\u2026");
      try {
        onConfirm(button);
      } catch (err) {
        endBusy(button);
        throw err;
      }
      return true;
    };
    const cancel = function (wasHolding) {
      const wasActive = holding;
      holding = false;
      activeHoldCancels.delete(cancelBound);
      clearTimer();
      releasePointerCapture();
      button.classList.remove("is-holding");
      if (wasActive) {
        labelNode.textContent = defaultLabel;
        button.setAttribute("aria-label", initialAriaLabel);
        if (wasHolding) {
          announce("Action cancelled.");
        }
      }
      return wasActive;
    };
    const cancelBound = function (wasHolding) {
      cancel(wasHolding);
    };
    const start = function () {
      if (holding || button.disabled || button.dataset.busy === "1" || !button.isConnected) {
        return;
      }
      holding = true;
      activeHoldCancels.add(cancelBound);
      button.classList.add("is-holding");
      if (typeof button.focus === "function") {
        try {
          button.focus({ preventScroll: true });
        } catch (err) {
          button.focus();
        }
      }
      button.setAttribute("aria-label", initialAriaLabel + " (holding; release or press Escape to cancel)");
      labelNode.textContent = opts.holdingLabel || "Keep holding\u2026";
      announce("Hold to confirm: " + ariaLabel + ". Release or press Escape to cancel.");
      timer = setTimeout(function () {
        timer = null;
        if (!holding) {
          return;
        }
        holding = false;
        activeHoldCancels.delete(cancelBound);
        button.classList.remove("is-holding");
        labelNode.textContent = defaultLabel;
        button.setAttribute("aria-label", initialAriaLabel);
        releasePointerCapture();
        if (!button.isConnected) {
          announce("Action cancelled.");
          return;
        }
        if (button.dataset.busy === "1") {
          return;
        }
        fire();
      }, HOLD_MS);
    };
    button.addEventListener("pointerdown", function (event) {
      if (event.button !== undefined && event.button !== 0) {
        return;
      }
      if (event.pointerType === "mouse" && event.button !== 0) {
        return;
      }
      clickSuppressed = true;
      activePointerId = typeof event.pointerId === "number" ? event.pointerId : null;
      if (activePointerId !== null && typeof button.setPointerCapture === "function") {
        try {
          button.setPointerCapture(activePointerId);
        } catch (err) {
          // Capture is best-effort; pointermove bounds still cancels.
        }
      }
      start();
    });
    button.addEventListener("pointermove", function (event) {
      if (!holding) {
        return;
      }
      if (activePointerId !== null && event.pointerId !== activePointerId) {
        return;
      }
      const rect = button.getBoundingClientRect();
      if (
        event.clientX < rect.left ||
        event.clientX > rect.right ||
        event.clientY < rect.top ||
        event.clientY > rect.bottom
      ) {
        cancel(true);
      }
    });
    button.addEventListener("pointerup", function () {
      cancel(false);
      releasePointerCapture();
      clearClickSoon();
    });
    button.addEventListener("pointerleave", function () {
      cancel(true);
    });
    button.addEventListener("pointercancel", function () {
      cancel(true);
      clearClickSoon();
    });
    button.addEventListener("lostpointercapture", function () {
      if (holding) {
        cancel(true);
      }
      clearClickSoon();
    });
    button.addEventListener("keydown", function (event) {
      if (event.altKey || event.ctrlKey || event.metaKey) {
        return;
      }
      if (event.key === " " || event.key === "Enter") {
        event.preventDefault();
        if (!event.repeat) {
          clickSuppressed = true;
          start();
        }
      } else if (event.key === "Escape") {
        if (holding) {
          event.preventDefault();
          cancel(true);
        }
      }
    });
    button.addEventListener("keyup", function (event) {
      if (event.key === " " || event.key === "Enter") {
        if (holding) {
          event.preventDefault();
        }
        cancel(false);
        clearClickSoon();
      }
    });
    button.addEventListener("blur", function () {
      cancel(false);
      clearClickSoon();
    });
    button.addEventListener("click", function (event) {
      event.preventDefault();
      if (event.detail > 0) {
        clickSuppressed = false;
        return;
      }
      if (clickSuppressed) {
        clickSuppressed = false;
        return;
      }
      if (holding || button.disabled || button.dataset.busy === "1" || !button.isConnected) {
        return;
      }
      requestAccessibleConfirm(
        "Confirm action",
        (opts.confirmMessage || ariaLabel) + ". This cannot be undone.",
        opts.confirmLabel || "Confirm",
        function () {
          if (button.isConnected && !button.disabled && button.dataset.busy !== "1") {
            fire();
          }
        }
      );
    });
    return button;
  }

  function makeHoldButton(label, className, onConfirm, options) {
    const button = make("button", {
      type: "button",
      class: className || "btn"
    });
    attachHoldBehavior(button, label, onConfirm, options);
    return button;
  }

  function collapseCard(node) {
    return new Promise(function (resolve) {
      if (!node || !node.classList || (window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)").matches)) {
        resolve();
        return;
      }
      node.classList.add("is-removing");
      let finished = false;
      const finish = function () {
        if (finished) {
          return;
        }
        finished = true;
        resolve();
      };
      node.addEventListener("animationend", finish, { once: true });
      setTimeout(finish, 260);
    });
  }

  function setDisclosure(toggleId, bodyId, open, shouldFocus) {
    const toggle = byId(toggleId);
    const body = byId(bodyId);
    if (!toggle || !body) {
      return;
    }
    const isOpen = Boolean(open);
    body.classList.toggle("is-open", isOpen);
    toggle.setAttribute("aria-expanded", isOpen ? "true" : "false");
    const closedLabel = toggle.getAttribute("data-closed-label") || toggle.textContent;
    const openLabel = toggle.getAttribute("data-open-label") || closedLabel;
    toggle.textContent = isOpen ? openLabel : closedLabel;
    if (isOpen && shouldFocus) {
      const candidates = body.querySelectorAll("input:not([type=hidden]), select, textarea");
      let target = null;
      for (let i = 0; i < candidates.length; i += 1) {
        if (!candidates[i].disabled) {
          target = candidates[i];
          break;
        }
      }
      if (target) {
        setTimeout(function () {
          if (body.classList.contains("is-open")) {
            target.focus();
          }
        }, 0);
      }
    }
  }

  function toggleDisclosure(toggleId, bodyId) {
    const body = byId(bodyId);
    if (!body) {
      return;
    }
    setDisclosure(toggleId, bodyId, !body.classList.contains("is-open"), true);
  }

  function bindDisclosure(toggleId, bodyId, options) {
    const toggle = byId(toggleId);
    const body = byId(bodyId);
    if (!toggle || !body) {
      return;
    }
    const opts = options || {};
    const close = function (viaToggle) {
      if (!body.classList.contains("is-open")) {
        return false;
      }
      if (typeof opts.canClose === "function" && !opts.canClose()) {
        return false;
      }
      setDisclosure(toggleId, bodyId, false, false);
      if (opts.errorId) {
        clearFormError(opts.errorId);
      }
      if (typeof opts.onClose === "function") {
        opts.onClose(viaToggle);
      }
      return true;
    };
    toggle.addEventListener("click", function () {
      if (body.classList.contains("is-open")) {
        close(true);
      } else {
        setDisclosure(toggleId, bodyId, true, true);
      }
    });
    body.addEventListener("keydown", function (event) {
      if (event.key !== "Escape") {
        return;
      }
      if (!body.classList.contains("is-open")) {
        return;
      }
      if (typeof opts.canClose === "function" && !opts.canClose()) {
        return;
      }
      event.preventDefault();
      close(false);
      toggle.focus();
    });
  }

  function showSkeleton(containerId, rows) {
    const container = byId(containerId);
    if (!container) {
      return;
    }
    clearNode(container);
    container.setAttribute("aria-busy", "true");
    const list = make("div", { class: "skeleton-list", "aria-hidden": "true" });
    const count = rows || 3;
    for (let i = 0; i < count; i += 1) {
      const row = make("div", { class: "skeleton-row" });
      row.appendChild(make("div", { class: "skeleton-line skeleton-title" }));
      row.appendChild(make("div", { class: "skeleton-line skeleton-text" }));
      row.appendChild(make("div", { class: "skeleton-line skeleton-short" }));
      list.appendChild(row);
    }
    container.appendChild(list);
  }

  function finishList(containerId) {
    const container = byId(containerId);
    if (!container) {
      return;
    }
    container.setAttribute("aria-busy", "false");
    container.classList.remove("is-loaded");
    container.classList.add("is-loaded");
  }

  function updateTabPill() {
    const nav = document.querySelector(".settings-tabs");
    const pill = byId("tab-pill");
    if (!nav || !pill) {
      return;
    }
    const active = nav.querySelector(".nav-tab.is-active");
    if (!active || active.hidden || nav.offsetParent === null || active.offsetWidth === 0) {
      nav.classList.remove("has-pill");
      return;
    }
    nav.classList.add("has-pill");
    const navRect = nav.getBoundingClientRect();
    const activeRect = active.getBoundingClientRect();
    nav.style.setProperty("--pill-x", (activeRect.left - navRect.left + nav.scrollLeft) + "px");
    nav.style.setProperty("--pill-y", (activeRect.top - navRect.top + nav.scrollTop) + "px");
    nav.style.setProperty("--pill-w", activeRect.width + "px");
    nav.style.setProperty("--pill-h", activeRect.height + "px");
  }

  function scheduleTabPill() {
    updateTabPill();
    if (typeof window.requestAnimationFrame === "function") {
      window.requestAnimationFrame(updateTabPill);
    }
  }

  function getVisibleTabs() {
    const tabs = [];
    document.querySelectorAll(".nav-tab").forEach(function (button) {
      if (!button.hidden && button.offsetParent !== null) {
        tabs.push(button);
      }
    });
    return tabs;
  }

  function scrollTabIntoView(tab) {
    if (!tab) {
      return;
    }
    const nav = tab.closest ? tab.closest(".tabs") : document.querySelector(".settings-tabs");
    if (!nav) {
      return;
    }
    if (nav.scrollWidth > nav.clientWidth) {
      const left = tab.offsetLeft;
      const right = left + tab.offsetWidth;
      if (left < nav.scrollLeft) {
        nav.scrollLeft = left;
      } else if (right > nav.scrollLeft + nav.clientWidth) {
        nav.scrollLeft = right - nav.clientWidth;
      }
    }
    if (nav.scrollHeight > nav.clientHeight) {
      const top = tab.offsetTop;
      const bottom = top + tab.offsetHeight;
      if (top < nav.scrollTop) {
        nav.scrollTop = top;
      } else if (bottom > nav.scrollTop + nav.clientHeight) {
        nav.scrollTop = bottom - nav.clientHeight;
      }
    }
  }

  function showListMessage(containerId, text) {
    const container = byId(containerId);
    clearNode(container);
    if (text) {
      container.appendChild(make("p", { class: "status" }, text));
    }
  }

  function extractMessage(payload) {
    if (payload && typeof payload === "object") {
      const errorValue = payload.error;
      if (errorValue && typeof errorValue === "object" && typeof errorValue.message === "string") {
        return errorValue.message;
      }
      if (typeof errorValue === "string") {
        if (typeof payload.message === "string" && payload.message) {
          return payload.message;
        }
        return errorValue;
      }
      if (typeof payload.message === "string") {
        return payload.message;
      }
    } else if (typeof payload === "string" && payload.trim()) {
      return payload.trim();
    }
    return "";
  }

  function ApiError(status, message) {
    this.name = "ApiError";
    this.status = status;
    this.message = message;
  }
  ApiError.prototype = Object.create(Error.prototype);
  ApiError.prototype.constructor = ApiError;

  async function buildApiError(response) {
    let payload = null;
    const contentType = response.headers.get("content-type") || "";
    try {
      if (contentType.indexOf("application/json") !== -1) {
        payload = await response.json();
      } else {
        const text = await response.text();
        if (text && text.length <= 300 && text.indexOf("<") === -1 && text.indexOf(">") === -1) {
          payload = text;
        }
      }
    } catch (err) {
      payload = null;
    }
    let message = extractMessage(payload);
    const retryAfter = response.headers.get("retry-after");
    if (retryAfter) {
      message = (message ? message + " " : "") + "Retry after " + retryAfter + " seconds.";
    }
    if (!message) {
      message = response.statusText || "Request failed.";
    }
    return new ApiError(response.status, "HTTP " + response.status + ": " + message);
  }

  async function api(path, options) {
    const opts = options || {};
    const method = opts.method || "GET";
    const init = {
      method: method,
      credentials: "same-origin",
      headers: {}
    };
    if (opts.body !== undefined) {
      init.headers["Content-Type"] = "application/json";
      init.body = JSON.stringify(opts.body);
    }
    let response;
    try {
      response = await fetch(path, init);
    } catch (err) {
      throw new Error("Network error: could not reach the server.");
    }
    if (!response.ok) {
      throw await buildApiError(response);
    }
    if (response.status === 204) {
      return null;
    }
    if (opts.expectText) {
      return response.text();
    }
    const contentType = response.headers.get("content-type") || "";
    if (contentType.indexOf("application/json") !== -1) {
      return response.json();
    }
    return response.text();
  }

  async function fetchAll(path, key) {
    const all = [];
    let offset = 0;
    let total = null;
    for (let pageIndex = 0; pageIndex < MAX_OPTION_PAGES; pageIndex += 1) {
      if (total !== null && offset >= total) {
        break;
      }
      const separator = path.indexOf("?") === -1 ? "?" : "&";
      const page = await api(path + separator + "limit=" + OPTION_PAGE_SIZE + "&offset=" + offset);
      const items = page && Array.isArray(page[key]) ? page[key] : null;
      if (!items) {
        throw new Error("Unexpected response from server while loading a complete list.");
      }
      items.forEach(function (item) {
        all.push(item);
      });
      total = typeof page.total === "number" ? page.total : all.length;
      offset += items.length;
      if (items.length === 0 || items.length < OPTION_PAGE_SIZE || offset >= total) {
        break;
      }
    }
    if (total === null) {
      total = all.length;
    }
    if (offset < total || all.length < total) {
      throw new Error(
        "List is too large or changed while loading; refusing to use an incomplete list (" +
        all.length + " of " + total + " loaded). Narrow the result or retry."
      );
    }
    return all;
  }

  async function reloadIfOffsetClamped(offsetKey, data, items, reload) {
    if (!items || items.length !== 0) {
      return false;
    }
    const total = data && typeof data.total === "number" ? data.total : 0;
    const limit = data && typeof data.limit === "number" && data.limit > 0 ? data.limit : PAGE_SIZE;
    const current = state.offsets[offsetKey] || 0;
    if (current <= 0) {
      state.offsets[offsetKey] = 0;
      return false;
    }
    const lastOffset = total > 0 ? Math.floor((total - 1) / limit) * limit : 0;
    const target = lastOffset < current ? lastOffset : 0;
    state.offsets[offsetKey] = target;
    await reload();
    return true;
  }

  function applySessionUser(user) {
    const wasAdmin = isAdmin();
    state.user = user;
    renderUserIdentity();
    applyAdminVisibility();
    const nowAdmin = isAdmin();
    if (wasAdmin && !nowAdmin) {
      resetDashboardForm();
      if (state.settingsTab === "users" || state.settingsTab === "tokens" || state.settingsTab === "cameras") {
        if (state.activePage === "settings") {
          switchSettingsTab("sites");
        } else {
          state.settingsTab = "sites";
          updateSettingsTabs();
        }
      }
    }
    const activeTabButton = updateSettingsTabs();
    if (state.activePage === "settings") {
      scrollTabIntoView(activeTabButton);
    }
    scheduleTabPill();
    return { wasAdmin: wasAdmin, changed: wasAdmin !== nowAdmin };
  }

  async function revalidateUiSession() {
    try {
      const user = await api("/api/v1/auth/me");
      if (!state.user || state.user.id !== user.id) {
        state.user = user;
        enterApp();
        return { user: user, userChanged: true, roleChanged: false };
      }
      const result = applySessionUser(user);
      return { user: user, userChanged: false, roleChanged: result.changed };
    } catch (err) {
      if (err && err.status === 401) {
        enterLoginView("Your session has expired. Please sign in again.", "error");
        return null;
      }
      throw err;
    }
  }

  function getCameraUiState() {
    return {
      loggedIn: !!state.user,
      activePage: state.activePage,
      settingsTab: state.settingsTab,
      isAdmin: isAdmin()
    };
  }

  async function handleActionError(err) {
    if (err && err.status === 401) {
      enterLoginView("Your session has expired. Please sign in again.", "error");
      return;
    }
    if (err && err.status === 403) {
      const original = err.message || "Request forbidden.";
      let user;
      try {
        user = await api("/api/v1/auth/me");
      } catch (refreshErr) {
        if (refreshErr && refreshErr.status === 401) {
          enterLoginView("Your session has expired. Please sign in again.", "error");
        } else {
          enterLoginView("Your permissions could not be verified. Please sign in again.", "error");
        }
        return;
      }
      const result = applySessionUser(user);
      let suffix = "";
      if (!isAdmin()) {
        suffix = result.wasAdmin
          ? " Your permissions changed; admin controls were hidden."
          : " Your session does not have permission for that action.";
      }
      notify(original + suffix, "error");
      return;
    }
    notify(err && err.message ? err.message : "Request failed.", "error");
  }

  async function runAction(action, options) {
    const opts = options || {};
    try {
      return await action();
    } catch (err) {
      if (err && err.status === 401 && !opts.keepLogin) {
        enterLoginView("Your session has expired. Please sign in again.", "error");
        return undefined;
      }
      await handleActionError(err);
      return undefined;
    }
  }

  function beginListLoad(key) {
    const next = (state.listGenerations[key] || 0) + 1;
    state.listGenerations[key] = next;
    if (key === "devices") {
      state.deviceListGeneration = next;
    }
    return next;
  }

  function bumpAllListGenerations() {
    Object.keys(state.listGenerations).forEach(function (key) {
      state.listGenerations[key] += 1;
    });
    state.deviceListGeneration = state.listGenerations.devices;
  }

  async function runListLoad(key, containerId, rows, pagerId, action) {
    const generation = beginListLoad(key);
    const isCurrent = function () {
      return state.listGenerations[key] === generation;
    };
    showSkeleton(containerId, rows);
    if (pagerId) {
      clearNode(byId(pagerId));
    }
    let ok = false;
    try {
      ok = await action(isCurrent);
    } catch (err) {
      if (!isCurrent()) {
        return false;
      }
      if (err && err.status === 401) {
        enterLoginView("Your session has expired. Please sign in again.", "error");
      } else {
        await handleActionError(err);
      }
      ok = false;
    }
    if (!isCurrent()) {
      return ok === true;
    }
    if (!ok) {
      const list = byId(containerId);
      if (list && list.getAttribute("aria-busy") === "true") {
        showListMessage(containerId, "Could not load this list.");
      }
    }
    return ok;
  }

  function resetOffsets() {
    Object.keys(state.offsets).forEach(function (key) {
      state.offsets[key] = 0;
    });
  }

  function clearTokenReveal() {
    const field = byId("new-token-field");
    if (field) {
      field.value = "";
    }
    const panel = byId("token-reveal");
    if (panel) {
      panel.hidden = true;
    }
    const status = byId("copy-status");
    if (status) {
      status.textContent = "";
    }
  }

  function stopDashboardLive() {
    if (state.dashboardLiveTimer) {
      clearInterval(state.dashboardLiveTimer);
      state.dashboardLiveTimer = null;
    }
    state.dashboardLiveGeneration += 1;
    state.dashboardLiveInFlight = false;
    state.dashboardLiveSnapshot = "";
    state.dashboardChannel = "";
    if (state.dashboardPort) {
      try {
        state.dashboardPort.close();
      } catch (err) {
        // The port may already be closed by a destroyed frame.
      }
      state.dashboardPort = null;
    }
  }

  function dashboardChannelToken() {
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

  function loadDashboardFrame() {
    var frame = byId("dashboard-frame");
    var id = state.selectedDashboardId;
    if (!frame || !id) {
      return;
    }
    var channel = dashboardChannelToken();
    state.dashboardChannel = channel;
    state.dashboardLiveSnapshot = "";
    state.dashboardLiveInFlight = false;
    state.dashboardLiveFailures = 0;
    frame.setAttribute("src", "/api/v1/dashboards/" + encodeURIComponent(id) + "/html#castellan-channel=" + channel);
  }

  function postDashboardMessage(payload) {
    var port = state.dashboardPort;
    if (!port || !state.dashboardChannel) {
      return false;
    }
    // The dashboard iframe has an opaque origin, so parent -> frame updates
    // and actions use the dedicated MessagePort created by the trusted
    // runtime during the channel-authenticated handshake. No window-level
    // postMessage and no wildcard origin are used, so a document that
    // navigates the iframe later cannot receive snapshots or forge actions.
    try {
      port.postMessage(payload);
      return true;
    } catch (err) {
      return false;
    }
  }

  async function refreshDashboardLive() {
    var id = state.selectedDashboardId;
    var viewer = byId("dashboard-viewer");
    if (!id || !viewer || viewer.hidden || state.activePage !== "dashboards") {
      return;
    }
    if (typeof document.hidden === "boolean" && document.hidden) {
      return;
    }
    if (state.dashboardLiveInFlight) {
      return;
    }
    if (state.dashboardActionBusy) {
      return;
    }
    var generation = state.dashboardLiveGeneration;
    var channel = state.dashboardChannel;
    if (!channel || !state.dashboardPort) {
      return;
    }
    state.dashboardLiveInFlight = true;
    try {
      var data = await api("/api/v1/dashboards/" + encodeURIComponent(id) + "/live");
      if (generation !== state.dashboardLiveGeneration || state.selectedDashboardId !== id) {
        return;
      }
      if (!data || typeof data !== "object" || !data.entities || typeof data.entities !== "object" || Array.isArray(data.entities)) {
        return;
      }
      if (state.dashboardLiveFailures >= 2) {
        postDashboardMessage({ type: "castellan:connection", ok: true });
      }
      state.dashboardLiveFailures = 0;
      var serialized;
      try {
        serialized = JSON.stringify([data.entities, data.lists || {}]);
      } catch (err) {
        return;
      }
      if (serialized === state.dashboardLiveSnapshot) {
        return;
      }
      if (postDashboardMessage({
        type: "castellan:update",
        entities: data.entities, lists: data.lists || {}
      })) {
        state.dashboardLiveSnapshot = serialized;
      }
    } catch (err) {
      if (err && err.status === 401) {
        enterLoginView("Your session has expired. Please sign in again.", "error");
        return;
      }
      // Transient poll failures are retried on the next interval without
      // toasting or resetting the iframe. Repeated ones mark values as old.
      if (generation === state.dashboardLiveGeneration) {
        state.dashboardLiveFailures += 1;
        if (state.dashboardLiveFailures >= 2) {
          postDashboardMessage({ type: "castellan:connection", ok: false });
        }
      }
    } finally {
      if (generation === state.dashboardLiveGeneration) {
        state.dashboardLiveInFlight = false;
      }
    }
  }

  function startDashboardLive() {
    stopDashboardLive();
    loadDashboardFrame();
    state.dashboardLiveTimer = setInterval(function () {
      refreshDashboardLive();
    }, DASHBOARD_LIVE_INTERVAL_MS);
  }

  function updateDashboardNavActive() {
    document.querySelectorAll(".dashboard-nav-item").forEach(function (button) {
      const active = button.getAttribute("data-dashboard-id") === state.selectedDashboardId;
      button.classList.toggle("is-active", active);
      if (active) {
        button.setAttribute("aria-current", "page");
      } else {
        button.removeAttribute("aria-current");
      }
    });
  }

  function closeDashboardViewer() {
    stopDashboardLive();
    state.selectedDashboardId = null;
    const viewer = byId("dashboard-viewer");
    if (viewer) {
      viewer.hidden = true;
    }
    const frame = byId("dashboard-frame");
    if (frame) {
      frame.removeAttribute("src");
      frame.setAttribute("title", "Sandboxed dashboard content");
    }
    const placeholder = byId("dashboard-placeholder");
    if (placeholder) {
      placeholder.hidden = false;
    }
    document.body.classList.remove("is-dashboard-view");
    updateDashboardNavActive();
  }

  function clearAppContent() {
    stopDashboardLive();
    if (cameraUi() && typeof cameraUi().resetAll === "function") {
      cameraUi().resetAll();
    }
    state.dashboardEditGeneration += 1;
    bumpAllListGenerations();
    state.dashboardOriginal = null;
    document.querySelectorAll(".is-busy").forEach(function (button) {
      endBusy(button);
    });
    ["dashboard-nav", "dashboards-list", "dashboards-pager", "sites-list", "sites-pager",
      "devices-list", "devices-pager", "buckets-list", "users-list", "users-pager",
      "groups-list", "groups-pager", "group-members-list", "tokens-list",
      "tokens-pager", "dashboard-groups", "add-member-user", "token-user"].forEach(function (id) {
      clearNode(byId(id));
    });
    const viewer = byId("dashboard-viewer");
    if (viewer) {
      viewer.hidden = true;
    }
    const placeholder = byId("dashboard-placeholder");
    if (placeholder) {
      placeholder.hidden = false;
    }
    document.body.classList.remove("is-dashboard-view");
    const frame = byId("dashboard-frame");
    if (frame) {
      frame.removeAttribute("src");
    }
    const membersPanel = byId("group-members-panel");
    if (membersPanel) {
      membersPanel.hidden = true;
    }
    ["dashboard-form", "site-form", "user-form", "group-form", "token-form", "password-form", "add-member-form"].forEach(function (id) {
      const form = byId(id);
      if (form) {
        form.reset();
      }
    });
    const dashboardId = byId("dashboard-id");
    if (dashboardId) {
      dashboardId.value = "";
    }
    const dashboardTitle = byId("dashboard-form-title");
    if (dashboardTitle) {
      dashboardTitle.textContent = "Create dashboard";
    }
    const dashboardSubmit = byId("dashboard-submit");
    if (dashboardSubmit) {
      dashboardSubmit.textContent = "Create dashboard";
    }
    const dashboardCancel = byId("dashboard-cancel");
    if (dashboardCancel) {
      dashboardCancel.hidden = true;
    }
    const dashboardReload = byId("dashboard-reload");
    if (dashboardReload) {
      dashboardReload.hidden = true;
    }
    clearFormError("dashboard-error");
    clearFormError("site-error");
    clearFormError("bucket-error");
    clearFormError("user-error");
    clearFormError("group-error");
    clearFormError("token-error");
    clearFormError("password-error");
    clearFormError("add-member-error");
    setDisclosure("dashboard-toggle", "dashboard-form-body", false, false);
    setDisclosure("site-toggle", "site-form-body", false, false);
    setDisclosure("bucket-toggle", "bucket-form-body", false, false);
    setDisclosure("user-toggle", "user-form-body", false, false);
    setDisclosure("group-toggle", "group-form-body", false, false);
    setDisclosure("token-toggle", "token-form-body", false, false);
    clearTokenReveal();
    state.tokenUsers = [];
    state.selectedDashboardId = null;
    state.selectedSiteId = null;
    state.selectedSiteName = "";
    state.selectedGroupId = null;
    state.selectedGroupName = "";
    resetDeviceFilters();
    clearDeviceFilterOptions();
  }

  function clearDeviceFilterOptions() {
    [["device-area-filter", "All areas"], ["device-floor-filter", "All floors"], ["device-bucket-filter", "All buckets"]].forEach(function (pair) {
      const select = byId(pair[0]);
      if (!select) {
        return;
      }
      clearNode(select);
      select.appendChild(make("option", { value: "" }, pair[1]));
      select.value = "";
    });
    state.deviceFilterOptionsSiteId = null;
  }

  function resetDashboardForm() {
    state.dashboardEditGeneration += 1;
    state.dashboardOriginal = null;
    const form = byId("dashboard-form");
    if (form) {
      form.reset();
    }
    const idField = byId("dashboard-id");
    if (idField) {
      idField.value = "";
    }
    const title = byId("dashboard-form-title");
    if (title) {
      title.textContent = "Create dashboard";
    }
    const submit = byId("dashboard-submit");
    if (submit) {
      submit.textContent = "Create dashboard";
    }
    const cancel = byId("dashboard-cancel");
    if (cancel) {
      cancel.hidden = true;
    }
    const reload = byId("dashboard-reload");
    if (reload) {
      reload.hidden = true;
    }
    clearNode(byId("dashboard-groups"));
    const publicBox = byId("dashboard-public");
    if (publicBox) {
      publicBox.checked = false;
    }
    syncDashboardSharingControls();
    clearFormError("dashboard-error");
    setDisclosure("dashboard-toggle", "dashboard-form-body", false, false);
  }

  function renderUserIdentity() {
    const user = state.user;
    const label = byId("user-label");
    const role = byId("user-role");
    const accountUser = byId("account-user");
    const avatar = byId("user-avatar");
    if (!user) {
      if (label) {
        label.textContent = "";
      }
      if (role) {
        role.textContent = "";
      }
      if (accountUser) {
        accountUser.textContent = "";
      }
      if (avatar) {
        avatar.textContent = "";
        avatar.removeAttribute("title");
      }
      const sidebarUserEmpty = byId("sidebar-user");
      if (sidebarUserEmpty) {
        sidebarUserEmpty.removeAttribute("title");
      }
      return;
    }
    const base = user.display_name ? user.display_name + " (" + user.username + ")" : user.username;
    if (label) {
      label.textContent = base;
    }
    if (role) {
      role.textContent = user.is_admin ? "Admin" : "Member";
    }
    if (accountUser) {
      accountUser.textContent = base;
    }
    if (avatar) {
      const source = user.username || user.display_name || "";
      avatar.textContent = source ? source.charAt(0).toUpperCase() : "?";
      avatar.setAttribute("title", base + " (" + (user.is_admin ? "Admin" : "Member") + ")");
    }
    const sidebarUser = byId("sidebar-user");
    if (sidebarUser) {
      sidebarUser.setAttribute("title", base + " (" + (user.is_admin ? "Admin" : "Member") + ")");
    }
  }

  function applyAdminVisibility() {
    const admin = isAdmin();
    document.querySelectorAll(".admin-only").forEach(function (node) {
      node.hidden = !admin;
    });
    scheduleTabPill();
  }

  function enterLoginView(message, kind) {
    state.user = null;
    state.activePage = "dashboards";
    state.settingsTab = "sites";
    state.drawerOpen = false;
    resetOffsets();
    clearAppContent();
    clearAllFormErrors();
    const loginView = byId("login-view");
    if (loginView) {
      loginView.hidden = false;
    }
    const setupView = byId("setup-view");
    if (setupView) {
      setupView.hidden = true;
    }
    const shell = byId("app-shell");
    if (shell) {
      shell.hidden = true;
    }
    const password = byId("login-password");
    if (password) {
      password.value = "";
    }
    renderUserIdentity();
    clearAllNotifications();
    applySidebarState();
    if (message) {
      notify(message, kind || "error");
    }
    scheduleTabPill();
  }

  function enterSetupView() {
    state.user = null;
    state.activePage = "dashboards";
    state.settingsTab = "sites";
    state.drawerOpen = false;
    resetOffsets();
    clearAppContent();
    clearAllFormErrors();
    const loginView = byId("login-view");
    if (loginView) {
      loginView.hidden = true;
    }
    const setupView = byId("setup-view");
    if (setupView) {
      setupView.hidden = false;
    }
    const shell = byId("app-shell");
    if (shell) {
      shell.hidden = true;
    }
    const password = byId("setup-password");
    if (password) {
      password.value = "";
    }
    const confirm = byId("setup-confirm");
    if (confirm) {
      confirm.value = "";
    }
    renderUserIdentity();
    clearAllNotifications();
    applySidebarState();
    const username = byId("setup-username");
    if (username && document.activeElement !== username) {
      username.focus();
    }
    scheduleTabPill();
  }

  async function showAuthView(message, kind) {
    try {
      const status = await api("/api/v1/setup/status");
      if (status && status.needs_setup === true) {
        enterSetupView();
        return;
      }
      enterLoginView(message || "", kind);
    } catch (err) {
      enterLoginView(
        err && err.message ? err.message : "Unable to check setup status.",
        "error"
      );
    }
  }

  function enterApp() {
    resetOffsets();
    clearAppContent();
    clearAllFormErrors();
    state.activePage = "dashboards";
    state.settingsTab = "sites";
    state.drawerOpen = false;
    const loginView = byId("login-view");
    if (loginView) {
      loginView.hidden = true;
    }
    const setupView = byId("setup-view");
    if (setupView) {
      setupView.hidden = true;
    }
    const shell = byId("app-shell");
    if (shell) {
      shell.hidden = false;
    }
    renderUserIdentity();
    applyAdminVisibility();
    applySidebarState();
    clearAllNotifications();
    updatePrimaryNav();
    switchPage("dashboards");
    if (cameraUi() && typeof cameraUi().onEnterApp === "function") {
      cameraUi().onEnterApp();
    }
    scheduleTabPill();
  }

  async function checkSession() {
    try {
      const user = await api("/api/v1/auth/me");
      state.user = user;
      enterApp();
    } catch (err) {
      if (err && err.status === 401) {
        await showAuthView("");
      } else {
        enterLoginView(err && err.message ? err.message : "Unable to check session.", "error");
      }
    }
  }

  function shortDate(value) {
    const date = new Date(value);
    return Number.isNaN(date.getTime()) ? String(value) : date.toLocaleDateString(undefined, { dateStyle: "medium" });
  }

  function renderPager(containerId, data, count, offsetKey, reload) {
    const container = byId(containerId);
    if (!container) {
      return;
    }
    clearNode(container);
    const total = data && typeof data.total === "number" ? data.total : 0;
    const limit = data && typeof data.limit === "number" ? data.limit : PAGE_SIZE;
    const offset = data && typeof data.offset === "number" ? data.offset : state.offsets[offsetKey];
    // One page needs no pager.
    if (offset <= 0 && total <= limit) {
      return;
    }
    const start = count === 0 ? 0 : offset + 1;
    const end = offset + count;
    const info = make("span", { class: "meta" }, count === 0 ? "0 of " + total : start + "-" + end + " of " + total);
    const controls = make("div", { class: "pager-controls" });
    const prev = make("button", {
      type: "button",
      class: "btn",
      disabled: offset <= 0
    }, "Previous");
    prev.addEventListener("click", function () {
      state.offsets[offsetKey] = Math.max(0, offset - limit);
      reload();
    });
    const next = make("button", {
      type: "button",
      class: "btn",
      disabled: total === 0 || offset + limit >= total
    }, "Next");
    next.addEventListener("click", function () {
      state.offsets[offsetKey] = offset + limit;
      reload();
    });
    controls.appendChild(prev);
    controls.appendChild(info);
    controls.appendChild(next);
    container.appendChild(controls);
  }

  function populateSiteSelect(select, sites, selectedId, includePlaceholder) {
    clearNode(select);
    if (includePlaceholder) {
      select.appendChild(make("option", { value: "" }, "Select a site"));
    }
    sites.forEach(function (site) {
      let label = site.name || "Unnamed site";
      if (site.ok === false) {
        label += " (sync issue)";
      }
      select.appendChild(make("option", { value: String(site.id) }, label));
    });
    if (selectedId) {
      let found = false;
      for (let i = 0; i < select.options.length; i += 1) {
        if (select.options[i].value === String(selectedId)) {
          found = true;
          break;
        }
      }
      if (!found) {
        select.appendChild(make("option", { value: String(selectedId) }, "Site " + selectedId));
      }
      select.value = String(selectedId);
    }
  }

  function populateGroupCheckboxes(container, groups, selectedIds) {
    clearNode(container);
    if (!groups.length) {
      container.appendChild(make("span", { class: "muted" }, "No groups exist yet."));
      return;
    }
    const selected = {};
    selectedIds.forEach(function (id) {
      selected[String(id)] = true;
    });
    groups.forEach(function (group) {
      const checkbox = make("input", { type: "checkbox", value: String(group.id) });
      checkbox.checked = !!selected[String(group.id)];
      container.appendChild(make("label", { class: "checkbox-label" }, checkbox, " " + (group.name || "Unnamed group")));
    });
  }

  function syncDashboardSharingControls() {
    const publicBox = byId("dashboard-public");
    const container = byId("dashboard-groups");
    if (!container) {
      return;
    }
    const isPublic = !!(publicBox && publicBox.checked);
    container.querySelectorAll("input[type=checkbox]").forEach(function (checkbox) {
      checkbox.disabled = isPublic;
    });
  }

  function selectedDashboardGroupIds() {
    const ids = [];
    const publicBox = byId("dashboard-public");
    if (publicBox && publicBox.checked) {
      return ids;
    }
    const container = byId("dashboard-groups");
    if (!container) {
      return ids;
    }
    container.querySelectorAll("input[type=checkbox]").forEach(function (checkbox) {
      if (checkbox.checked && checkbox.value) {
        ids.push(checkbox.value);
      }
    });
    return ids;
  }

  async function loadDashboardOptions() {
    if (!isAdmin()) {
      return;
    }
    const idField = byId("dashboard-id");
    const editing = !!(idField && idField.value);
    await runAction(async function () {
      const groups = await fetchAll("/api/v1/groups", "groups");
      const nowEditing = !!(byId("dashboard-id") && byId("dashboard-id").value);
      if (!isAdmin()) {
        return;
      }
      if (!editing && !nowEditing) {
        populateGroupCheckboxes(byId("dashboard-groups"), groups, []);
        syncDashboardSharingControls();
      }
    });
  }

  function renderDashboardNav(items) {
    const container = byId("dashboard-nav");
    if (!container) {
      return;
    }
    clearNode(container);
    if (!items.length) {
      container.appendChild(make("p", { class: "dashboard-nav-empty" }, "No dashboards"));
    } else {
      const tree = make("ul", {
        class: "dashboard-nav-list",
        "aria-label": "Dashboards"
      });
      items.forEach(function (item) {
        const leaf = make("li", { class: "dashboard-nav-leaf" });
        const button = make("button", {
          type: "button",
          class: "dashboard-nav-item",
          title: "Open " + (item.name || "untitled dashboard")
        });
        button.setAttribute("data-dashboard-id", item.id);
        button.appendChild(make("span", { class: "dashboard-nav-label" }, item.name || "Untitled dashboard"));
        button.addEventListener("click", function () {
          viewDashboard(item);
        });
        leaf.appendChild(button);
        tree.appendChild(leaf);
      });
      container.appendChild(tree);
    }
    finishList("dashboard-nav");
    updateDashboardNavActive();
  }

  async function loadDashboardTree() {
    await runListLoad("dashboardTree", "dashboard-nav", 3, null, async function (isCurrent) {
      const items = await fetchAll("/api/v1/dashboards", "dashboards");
      if (!isCurrent()) {
        return true;
      }
      renderDashboardNav(items);
      return true;
    });
  }

  function renderDashboards(data) {
    const items = data && Array.isArray(data.dashboards) ? data.dashboards : [];
    const list = byId("dashboards-list");
    clearNode(list);
    if (!items.length) {
      list.appendChild(make("p", { class: "status" }, "No dashboards are visible to you."));
    } else {
      const ul = make("ul", { class: "card-list" });
      items.forEach(function (item) {
        const li = make("li", { class: "card" });
        li.appendChild(make("h3", null, item.name || "Untitled dashboard"));
        const metaParts = [];
        if (item.slug) {
          metaParts.push("Slug: " + item.slug);
        }
        if (item.is_public === true) {
          metaParts.push("Free-for-all (all active users)");
        }
        if (typeof item.revision === "number") {
          metaParts.push("Revision " + item.revision);
        }
        if (item.updated_at) {
          metaParts.push("Updated " + shortDate(item.updated_at));
        }
        if (metaParts.length) {
          li.appendChild(make("p", { class: "meta" }, metaParts.join(" \u00b7 ")));
        }
        const actions = make("div", { class: "actions" });
        actions.appendChild(makeButton("View", "btn", function () {
          viewDashboard(item);
        }));
        if (isAdmin()) {
          const editButton = makeButton("Edit", "btn", async function () {
            if (!beginBusy(editButton, "Loading")) {
              return;
            }
            try {
              await runAction(function () {
                return openDashboardEdit(item.id);
              });
            } finally {
              endBusy(editButton);
            }
          });
          actions.appendChild(editButton);
          actions.appendChild(makeHoldButton("Hold to delete", "btn danger", function (button) {
            return deleteDashboard(item, button);
          }, { ariaLabel: "Hold to delete dashboard " + (item.name || "untitled"), holdingLabel: "Keep holding\u2026", busyLabel: "Deleting" }));
        }
        li.appendChild(actions);
        ul.appendChild(li);
      });
      list.appendChild(ul);
    }
    finishList("dashboards-list");
    renderPager("dashboards-pager", data, items.length, "dashboards", loadDashboards);
  }

  async function loadDashboards() {
    await runListLoad("dashboards", "dashboards-list", 2, "dashboards-pager", async function (isCurrent) {
      const offset = state.offsets.dashboards;
      const data = await api("/api/v1/dashboards?limit=" + PAGE_SIZE + "&offset=" + offset);
      if (!isCurrent()) {
        return true;
      }
      if (!data || !Array.isArray(data.dashboards)) {
        throw new Error("Unexpected response from server.");
      }
      if (await reloadIfOffsetClamped("dashboards", data, data.dashboards, loadDashboards)) {
        return true;
      }
      if (!isCurrent()) {
        return true;
      }
      renderDashboards(data);
      return true;
    });
  }

  function viewDashboard(item) {
    const changedPage = state.activePage !== "dashboards";
    if (changedPage) {
      state.activePage = "dashboards";
      clearTokenReveal();
      clearAllFormErrors();
      clearNotification();
      updatePrimaryNav();
      if (cameraUi() && typeof cameraUi().onPageChange === "function") {
        cameraUi().onPageChange("dashboards");
      }
    }
    if (isMobileLayout() && state.drawerOpen) {
      closeDrawer(false);
    }
    state.selectedDashboardId = item.id;
    const viewer = byId("dashboard-viewer");
    const placeholder = byId("dashboard-placeholder");
    const frame = byId("dashboard-frame");
    if (viewer) {
      if (placeholder) {
        placeholder.hidden = true;
      }
      viewer.hidden = false;
      if (frame) {
        frame.setAttribute("title", (item.name || "Untitled dashboard") + " dashboard");
      }
      document.body.classList.add("is-dashboard-view");
      updateDashboardNavActive();
      startDashboardLive();
      const page = byId("page-dashboards");
      if (page) {
        try {
          page.focus({ preventScroll: true });
        } catch (err) {
          page.focus();
        }
      }
    }
    if (changedPage) {
      loadDashboardTree();
    }
  }

  function postDashboardActionResult(dashboardId, channel, payload) {
    if (state.selectedDashboardId !== dashboardId || channel !== state.dashboardChannel) {
      return false;
    }
    return postDashboardMessage(payload);
  }

  function parseDashboardBinding(raw) {
    if (typeof raw !== "string") {
      return null;
    }
    const match = /^(?:([A-Za-z0-9_-]{1,80}):)?([a-z_][a-z0-9_]*\.[a-z0-9_]+)$/.exec(raw);
    if (!match) {
      return null;
    }
    return { siteId: match[1] || "", entityId: match[2] };
  }

  async function performDashboardAction(dashboardId, entityId, action, requestId, channel, value) {
    if (state.dashboardActionBusy) {
      postDashboardActionResult(dashboardId, channel, {
        type: "castellan:action-result",
        request_id: requestId,
        entity_id: entityId,
        action: action,
        ok: false,
        message: "Another action is still in progress. Wait for it to finish."
      });
      return;
    }
    const binding = parseDashboardBinding(entityId);
    if (!binding) {
      return;
    }
    state.dashboardActionBusy = true;
    const label = { toggle: "toggled", turn_on: "turned on", turn_off: "turned off" }[action] || "set to " + value;
    try {
      const requestBody = { entity_id: binding.entityId, action: action };
      if (typeof value === "number") {
        requestBody.value = value;
      }
      if (binding.siteId) {
        requestBody.site_id = binding.siteId;
      }
      const result = await api("/api/v1/dashboards/" + encodeURIComponent(dashboardId) + "/actions", {
        method: "POST",
        body: requestBody
      });
      if (state.selectedDashboardId !== dashboardId) {
        return;
      }
      postDashboardActionResult(dashboardId, channel, {
        type: "castellan:action-result",
        request_id: requestId,
        entity_id: entityId,
        action: action,
        ok: true,
        state: result && result.state !== undefined ? result.state : null,
        attributes: result && result.attributes && typeof result.attributes === "object" ? result.attributes : null,
        can_control: true,
        read_back: !!(result && result.read_back === true),
        verified: false,
        message: "Action sent; Home Assistant reported state: " + String(result && result.state !== undefined && result.state !== null ? result.state : "")
      });
      notify("Action sent; read-back state (" + entityId + " " + label + "): " + String(result && result.state !== undefined && result.state !== null ? result.state : "unknown"), "success");
      if (result && result.state !== undefined && result.state !== null) {
        announce("Current state: " + String(result.state));
      }
    } catch (err) {
      if (state.selectedDashboardId === dashboardId) {
        postDashboardActionResult(dashboardId, channel, {
          type: "castellan:action-result",
          request_id: requestId,
          entity_id: entityId,
          action: action,
          ok: false,
          message: err && err.message ? err.message : "Action failed."
        });
      }
      await handleActionError(err);
    } finally {
      state.dashboardActionBusy = false;
    }
  }

  // History requests run one at a time so a large dashboard stays within the
  // server's concurrency limit.
  async function pumpDashboardHistory() {
    if (state.dashboardHistoryBusy) {
      return;
    }
    state.dashboardHistoryBusy = true;
    try {
      while (state.dashboardHistoryQueue.length) {
        const job = state.dashboardHistoryQueue.shift();
        if (job.channel !== state.dashboardChannel) {
          continue;
        }
        const reply = { type: "castellan:history-result", request_id: job.requestId, ok: false };
        try {
          reply.data = await api("/api/v1/dashboards/" + encodeURIComponent(job.dashboardId) + "/history?entity=" + encodeURIComponent(job.entityId) + "&range=" + job.range);
          reply.ok = true;
        } catch (err) {
          // The widget shows that history is unavailable.
        }
        postDashboardActionResult(job.dashboardId, job.channel, reply);
      }
    } finally {
      state.dashboardHistoryBusy = false;
    }
  }

  // Cycle requests run one at a time so a large dashboard stays within the
  // server's history concurrency limit.
  async function pumpDashboardCycle() {
    if (state.dashboardCycleBusy) {
      return;
    }
    state.dashboardCycleBusy = true;
    try {
      while (state.dashboardCycleQueue.length) {
        const job = state.dashboardCycleQueue.shift();
        if (job.channel !== state.dashboardChannel) {
          continue;
        }
        const reply = { type: "castellan:cycle-result", request_id: job.requestId, ok: false };
        try {
          reply.data = await api("/api/v1/dashboards/" + encodeURIComponent(job.dashboardId) + "/cycle?entity=" + encodeURIComponent(job.entityId) + "&cycle_start=" + encodeURIComponent(job.cycleStart) + "&site_id=" + encodeURIComponent(job.siteId));
          reply.ok = true;
        } catch {
          // The widget shows that the period total is not available.
        }
        postDashboardActionResult(job.dashboardId, job.channel, reply);
      }
    } finally {
      state.dashboardCycleBusy = false;
    }
  }

  function onDashboardPortMessage(data) {
    if (!data || typeof data !== "object" || (data.type !== "castellan:action" && data.type !== "castellan:history" && data.type !== "castellan:cycle")) {
      return;
    }
    const dashboardId = state.selectedDashboardId;
    const viewer = byId("dashboard-viewer");
    if (!dashboardId || !viewer || viewer.hidden || state.activePage !== "dashboards") {
      return;
    }
    if (!state.dashboardPort || !state.dashboardChannel) {
      return;
    }
    const requestId = typeof data.request_id === "string" ? data.request_id : "";
    if (!/^[A-Za-z0-9_-]{8,80}$/.test(requestId)) {
      return;
    }
    const entityId = typeof data.entity_id === "string" ? data.entity_id : "";
    if (data.type === "castellan:history") {
      if (parseDashboardBinding(entityId) && (data.range === "24h" || data.range === "7d")) {
        state.dashboardHistoryQueue.push({ dashboardId: dashboardId, channel: state.dashboardChannel, requestId: requestId, entityId: entityId, range: data.range });
        pumpDashboardHistory();
      }
      return;
    }
    if (data.type === "castellan:cycle") {
      if (parseDashboardBinding(entityId) && typeof data.cycle_start === "string" && /^(?:0[1-9]|1[0-2])-(?:0[1-9]|[12][0-9]|3[01])$/.test(data.cycle_start) &&
          typeof data.site_id === "string" && /^[A-Za-z0-9_-]{1,80}$/.test(data.site_id)) {
        state.dashboardCycleQueue.push({ dashboardId: dashboardId, channel: state.dashboardChannel, requestId: requestId, entityId: entityId, cycleStart: data.cycle_start, siteId: data.site_id });
        pumpDashboardCycle();
      }
      return;
    }
    const action = typeof data.action === "string" ? data.action : "";
    if (!parseDashboardBinding(entityId) || ["toggle", "turn_on", "turn_off", "set_brightness", "set_temperature"].indexOf(action) === -1) {
      return;
    }
    const value = action.indexOf("set_") === 0 && Number.isFinite(data.value) ? data.value : undefined;
    performDashboardAction(dashboardId, entityId, action, requestId, state.dashboardChannel, value);
  }

  function resetDashboardPort() {
    if (state.dashboardPort) {
      try {
        state.dashboardPort.close();
      } catch (err) {
        // Port may already be closed.
      }
      state.dashboardPort = null;
    }
    state.dashboardLiveSnapshot = "";
  }

  function onDashboardHello(event) {
    const data = event.data;
    if (!data || typeof data !== "object" || data.type !== "castellan:hello") {
      return;
    }
    // The per-load secret channel is the authenticator: it is generated by
    // this parent, reaches only the initial trusted document, and is never
    // sent back to a frame Window or included in snapshots. We deliberately
    // do not authenticate on opaque origin or event.source, which a later
    // navigation attacker document would also satisfy.
    if (typeof data.channel !== "string" || !state.dashboardChannel || data.channel !== state.dashboardChannel) {
      return;
    }
    if (state.dashboardPort) {
      return;
    }
    const ports = event.ports;
    if (!ports || ports.length !== 1 || !ports[0] || typeof ports[0].postMessage !== "function") {
      return;
    }
    const port = ports[0];
    state.dashboardPort = port;
    state.dashboardLiveSnapshot = "";
    port.onmessage = function (portEvent) {
      onDashboardPortMessage(portEvent.data);
    };
    if (typeof port.start === "function") {
      port.start();
    }
    refreshDashboardLive();
  }

  function sameStringSet(left, right) {
    const a = left.slice().map(String).sort();
    const b = right.slice().map(String).sort();
    if (a.length !== b.length) {
      return false;
    }
    for (let i = 0; i < a.length; i += 1) {
      if (a[i] !== b[i]) {
        return false;
      }
    }
    return true;
  }

  async function openDashboardEdit(id) {
    const generation = state.dashboardEditGeneration + 1;
    state.dashboardEditGeneration = generation;
    const results = await Promise.all([
      api("/api/v1/dashboards/" + encodeURIComponent(id)),
      api("/api/v1/dashboards/" + encodeURIComponent(id) + "/source"),
      fetchAll("/api/v1/groups", "groups")
    ]);
    if (generation !== state.dashboardEditGeneration || !isAdmin()) {
      return;
    }
    const detail = results[0];
    const html = results[1] && typeof results[1].html === "string" ? results[1].html : "";
    const groups = results[2];
    if (!detail || detail.id !== id || typeof detail.revision !== "number") {
      throw new Error("Dashboard changed while loading; reload and try again.");
    }
    const groupIds = Array.isArray(detail.group_ids) ? detail.group_ids.map(String) : [];
    byId("dashboard-id").value = detail.id;
    byId("dashboard-form-title").textContent = "Edit dashboard";
    byId("dashboard-name").value = detail.name || "";
    byId("dashboard-slug").value = detail.slug || "";
    byId("dashboard-html").value = html || "";
    const publicBox = byId("dashboard-public");
    if (publicBox) {
      publicBox.checked = detail.is_public === true;
    }
    populateGroupCheckboxes(byId("dashboard-groups"), groups, groupIds);
    syncDashboardSharingControls();
    byId("dashboard-ack").checked = false;
    clearFormError("dashboard-error");
    byId("dashboard-submit").textContent = "Save dashboard";
    setDisclosure("dashboard-toggle", "dashboard-form-body", true, true);
    byId("dashboard-cancel").hidden = false;
    const reloadButton = byId("dashboard-reload");
    if (reloadButton) {
      reloadButton.hidden = true;
    }
    state.dashboardOriginal = {
      id: detail.id,
      name: detail.name || "",
      slug: detail.slug || "",
      html: html || "",
      groupIds: groupIds,
      isPublic: detail.is_public === true,
      revision: detail.revision
    };
    const adminBlock = byId("dashboard-admin");
    if (adminBlock) {
      adminBlock.scrollIntoView({ block: "start" });
    }
  }

  async function deleteDashboard(item, button) {
    const card = button ? button.closest(".card") : null;
    try {
      await api("/api/v1/dashboards/" + encodeURIComponent(item.id), { method: "DELETE" });
      if (state.selectedDashboardId === item.id) {
        closeDashboardViewer();
      }
      if (card) {
        await collapseCard(card);
      }
      notify("Dashboard deleted.", "success");
      state.offsets.dashboards = 0;
      if (byId("dashboard-id") && byId("dashboard-id").value === item.id) {
        resetDashboardForm();
      }
      await loadDashboardOptions();
      await loadDashboards();
      await loadDashboardTree();
    } catch (err) {
      handleActionError(err);
    } finally {
      if (button) {
        endBusy(button);
      }
    }
  }

  function showDashboardConflict(err) {
    const reloadButton = byId("dashboard-reload");
    if (reloadButton) {
      reloadButton.hidden = false;
    }
    const message = err && err.message ? err.message : "Dashboard was changed by another request.";
    notify(message + " Your edits are preserved. Use Reload latest to discard them and edit the current version.", "error");
  }

  async function onDashboardSubmit(event) {
    event.preventDefault();
    clearNotification();
    clearFormError("dashboard-error");
    const button = byId("dashboard-submit");
    if (button.dataset.busy === "1") {
      return;
    }
    const id = byId("dashboard-id").value;
    const name = byId("dashboard-name").value.trim();
    const slug = byId("dashboard-slug").value.trim();
    const html = byId("dashboard-html").value;
    const publicBox = byId("dashboard-public");
    const isPublic = !!(publicBox && publicBox.checked);
    const acknowledge = byId("dashboard-ack").checked;
    if (!name) {
      showFormError("dashboard-error", "Enter a dashboard name.");
      return;
    }
    if (!html) {
      showFormError("dashboard-error", "Enter dashboard HTML.");
      return;
    }
    if (!id) {
      const createBody = {
        name: name,
        html: html,
        group_ids: selectedDashboardGroupIds(),
        is_public: isPublic,
        acknowledge_data_disclosure: acknowledge
      };
      if (slug) {
        createBody.slug = slug;
      }
      if (!beginBusy(button, "Creating")) {
        return;
      }
      try {
        await api("/api/v1/dashboards", { method: "POST", body: createBody });
        notify("Dashboard created.", "success");
        closeDashboardViewer();
        endBusy(button);
        resetDashboardForm();
        state.offsets.dashboards = 0;
        await loadDashboardOptions();
        await loadDashboards();
        await loadDashboardTree();
      } catch (err) {
        handleActionError(err);
      } finally {
        endBusy(button);
      }
      return;
    }

    const original = state.dashboardOriginal;
    if (!original || original.id !== id || typeof original.revision !== "number") {
      showFormError("dashboard-error", "Reload this dashboard before saving so the current revision is known.");
      return;
    }
    if (slug !== original.slug && !slug) {
      showFormError("dashboard-error", "A dashboard slug cannot be cleared once set. Enter a new 1-80 character [a-z0-9-] slug or restore the existing one.");
      return;
    }
    const currentGroups = selectedDashboardGroupIds();
    const body = { expected_revision: original.revision };
    let changed = false;
    if (name !== original.name) {
      body.name = name;
      changed = true;
    }
    if (slug !== original.slug) {
      body.slug = slug;
      changed = true;
    }
    if (html !== original.html) {
      body.html = html;
      changed = true;
    }
    if (!sameStringSet(currentGroups, original.groupIds)) {
      body.group_ids = currentGroups;
      changed = true;
    }
    if (isPublic !== original.isPublic) {
      body.is_public = isPublic;
      changed = true;
    }
    if (!changed) {
      notify("No dashboard changes to save.", "info");
      return;
    }
    body.acknowledge_data_disclosure = acknowledge;
    if (!beginBusy(button, "Saving")) {
      return;
    }
    try {
      const updated = await api("/api/v1/dashboards/" + encodeURIComponent(id), { method: "PATCH", body: body });
      let latest = updated;
      try {
        latest = await api("/api/v1/dashboards/" + encodeURIComponent(id));
      } catch (readErr) {
        if (readErr && readErr.status === 401) {
          await handleActionError(readErr);
          return;
        }
      }
      const revision = latest && typeof latest.revision === "number"
        ? latest.revision
        : (updated && typeof updated.revision === "number" ? updated.revision : "unknown");
      notify("Dashboard updated. Revision " + revision + " read back from server.", "success");
      closeDashboardViewer();
      endBusy(button);
      resetDashboardForm();
      state.offsets.dashboards = 0;
      await loadDashboardOptions();
      await loadDashboards();
      await loadDashboardTree();
    } catch (err) {
      if (err && err.status === 409) {
        showDashboardConflict(err);
      } else {
        await handleActionError(err);
      }
    } finally {
      endBusy(button);
    }
  }

  function renderSites(data) {
    const items = data && Array.isArray(data.sites) ? data.sites : [];
    const list = byId("sites-list");
    clearNode(list);
    if (!items.length) {
      list.appendChild(make("p", { class: "status" }, "No sites are visible to you."));
    } else {
      const ul = make("ul", { class: "card-list" });
      items.forEach(function (site) {
        const li = make("li", { class: "card" });
        li.appendChild(make("h3", null, site.name || "Unnamed site"));
        li.appendChild(make("p", { class: "meta" }, site.ok ? "Status: ok" : "Status: sync issue or pending"));
        if (isAdmin()) {
          const details = [];
          if (site.url) {
            details.push("URL: " + site.url);
          }
          if (site.token_stored) {
            details.push("Token: stored encrypted");
          } else if (site.token_env) {
            details.push("Token env: " + site.token_env);
          }
          if (site.ha_version) {
            details.push("HA version: " + site.ha_version);
          }
          if (site.location_name) {
            details.push("Location: " + site.location_name);
          }
          if (typeof site.entity_count === "number") {
            details.push("Entities: " + site.entity_count + " (unavailable: " + (site.unavailable_count || 0) + ")");
          }
          if (typeof site.area_count === "number") {
            details.push("Areas: " + site.area_count + " | Floors: " + (site.floor_count || 0));
          }
          if (site.last_seen_at) {
            details.push("Last seen: " + site.last_seen_at);
          }
          if (site.error) {
            details.push("Error: " + site.error);
          }
          if (details.length) {
            li.appendChild(make("p", { class: "meta" }, details.join(" \u00b7 ")));
          }
        }
        const actions = make("div", { class: "actions" });
        actions.appendChild(makeButton("View devices", "btn", function () {
          selectSite(site);
        }));
        if (isAdmin()) {
          const syncButton = makeButton("Sync now", "btn", async function () {
            if (!beginBusy(syncButton, "Syncing")) {
              return;
            }
            try {
              await syncSite(site);
            } finally {
              endBusy(syncButton);
            }
          });
          actions.appendChild(syncButton);
          const editPanel = make("div", { class: "bucket-edit-panel", hidden: true });
          const editButton = makeButton("Edit connection", "btn", function () {
            if (editPanel.hidden) {
              renderSiteEditPanel(editPanel, site);
              editPanel.hidden = false;
            } else {
              clearNode(editPanel);
              editPanel.hidden = true;
            }
          });
          actions.appendChild(editButton);
          const tokenPanel = make("div", { class: "bucket-edit-panel", hidden: true });
          const tokenButton = makeButton("Replace token", "btn", function () {
            if (tokenPanel.hidden) {
              renderSiteTokenEditor(tokenPanel, site);
              tokenPanel.hidden = false;
            } else {
              clearNode(tokenPanel);
              tokenPanel.hidden = true;
            }
          });
          actions.appendChild(tokenButton);
          actions.appendChild(makeHoldButton("Hold to delete", "btn danger", function (button) {
            return deleteSite(site, button);
          }, { ariaLabel: "Hold to delete connection " + (site.name || "site"), holdingLabel: "Keep holding\u2026", busyLabel: "Deleting" }));
          li.appendChild(actions);
          li.appendChild(editPanel);
          li.appendChild(tokenPanel);
        } else {
          li.appendChild(actions);
        }
        ul.appendChild(li);
      });
      list.appendChild(ul);
    }
    finishList("sites-list");
    renderPager("sites-pager", data, items.length, "sites", loadSites);
  }

  function renderSiteEditPanel(panel, site) {
    clearNode(panel);
    panel.hidden = false;
    const suffix = String(site.id).replace(/[^a-zA-Z0-9_-]/g, "_");
    const nameId = "site-edit-name-" + suffix;
    const urlId = "site-edit-url-" + suffix;
    const form = make("div", { class: "bucket-edit-form" });
    const nameField = make("div", { class: "field" });
    nameField.appendChild(make("label", { for: nameId }, "Connection name"));
    const nameInput = make("input", { id: nameId, type: "text", maxlength: "80", value: site.name || "", required: true });
    nameField.appendChild(nameInput);
    form.appendChild(nameField);
    const urlField = make("div", { class: "field" });
    urlField.appendChild(make("label", { for: urlId }, "Home Assistant URL"));
    const urlInput = make("input", { id: urlId, type: "url", value: site.url || "", required: true });
    urlField.appendChild(urlInput);
    urlField.appendChild(make("p", { class: "hint" }, "Changing the URL clears cached inventory and device bucket assignments and marks the next sync pending. Use Replace token to rotate the credential."));
    form.appendChild(urlField);
    panel.appendChild(form);
    const actions = make("div", { class: "actions" });
    const saveButton = makeButton("Save connection", "btn primary", async function () {
      if (!beginBusy(saveButton, "Saving")) {
        return;
      }
      try {
        const name = nameInput.value.trim();
        const url = urlInput.value.trim();
        if (!name || !url) {
          throw new Error("Enter a connection name and Home Assistant URL.");
        }
        await api("/api/v1/sites/" + encodeURIComponent(site.id), {
          method: "PATCH",
          body: { name: name, url: url }
        });
        const readBack = await api("/api/v1/sites/" + encodeURIComponent(site.id));
        if (!readBack || readBack.name !== name || readBack.url !== url) {
          throw new Error("Updated connection was not confirmed by server read-back.");
        }
        state.selectedSiteName = state.selectedSiteId === site.id ? name : state.selectedSiteName;
        clearNode(panel);
        panel.hidden = true;
        notify("Connection updated and verified by read-back.", "success");
        await loadSites();
        if (state.selectedSiteId === site.id) {
          if (url !== (site.url || "")) {
            resetDeviceFilters();
            loadDeviceFilterOptions(site.id);
          }
          await loadDevices(site.id);
        }
      } catch (err) {
        endBusy(saveButton);
        handleActionError(err);
      }
    });
    actions.appendChild(saveButton);
    actions.appendChild(makeButton("Cancel", "btn", function () {
      clearNode(panel);
      panel.hidden = true;
    }));
    panel.appendChild(actions);
  }

  async function deleteSite(site, button) {
    const card = button ? button.closest(".card") : null;
    try {
      await api("/api/v1/sites/" + encodeURIComponent(site.id), { method: "DELETE" });
      let gone = false;
      try {
        await api("/api/v1/sites/" + encodeURIComponent(site.id));
      } catch (err) {
        if (err && err.status === 404) {
          gone = true;
        } else {
          throw err;
        }
      }
      if (!gone) {
        throw new Error("Deleted connection was still returned by server read-back.");
      }
      if (card) {
        await collapseCard(card);
      }
      if (state.selectedSiteId === site.id) {
        state.selectedSiteId = null;
        state.selectedSiteName = "";
        resetDeviceFilters();
        showListMessage("devices-list", "Select a site to view its devices.");
        clearNode(byId("devices-pager"));
      }
      notify("Connection deleted and verified by read-back.", "success");
      state.offsets.sites = 0;
      await loadSites();
    } catch (err) {
      handleActionError(err);
    } finally {
      if (button) {
        endBusy(button);
      }
    }
  }

  function renderSiteTokenEditor(panel, site) {
    clearNode(panel);
    panel.hidden = false;
    const formId = "site-token-replace-" + String(site.id).replace(/[^a-zA-Z0-9_-]/g, "_");
    const form = make("div", { class: "bucket-edit-form" });
    const field = make("div", { class: "field" });
    field.appendChild(make("label", { for: formId }, "New Home Assistant token for " + (site.name || "site")));
    const input = make("input", {
      id: formId,
      type: "password",
      autocomplete: "new-password",
      required: true
    });
    field.appendChild(input);
    field.appendChild(make("p", { class: "hint" }, "The old token is replaced and cannot be read back. The new token is encrypted before storage."));
    form.appendChild(field);
    panel.appendChild(form);
    const actions = make("div", { class: "actions" });
    const saveButton = makeButton("Save token", "btn primary", async function () {
      if (!beginBusy(saveButton, "Saving")) {
        return;
      }
      try {
        const token = input.value.trim();
        if (!token) {
          throw new Error("Enter a Home Assistant token.");
        }
        await api("/api/v1/sites/" + encodeURIComponent(site.id), { method: "PATCH", body: { token: token } });
        const readBack = await api("/api/v1/sites/" + encodeURIComponent(site.id));
        if (!readBack || readBack.token_stored !== true) {
          throw new Error("Saved token was not confirmed by server read-back.");
        }
        input.value = "";
        clearNode(panel);
        panel.hidden = true;
        notify("Token saved and verified by read-back. Plaintext is never shown again.", "success");
        await loadSites();
      } catch (err) {
        endBusy(saveButton);
        handleActionError(err);
      }
    });
    actions.appendChild(saveButton);
    actions.appendChild(makeButton("Cancel", "btn", function () {
      input.value = "";
      clearNode(panel);
      panel.hidden = true;
    }));
    panel.appendChild(actions);
  }

  async function loadSites() {
    await runListLoad("sites", "sites-list", 2, "sites-pager", async function (isCurrent) {
      const offset = state.offsets.sites;
      const data = await api("/api/v1/sites?limit=" + PAGE_SIZE + "&offset=" + offset);
      if (!isCurrent()) {
        return true;
      }
      if (!data || !Array.isArray(data.sites)) {
        throw new Error("Unexpected response from server.");
      }
      if (await reloadIfOffsetClamped("sites", data, data.sites, loadSites)) {
        return true;
      }
      if (!isCurrent()) {
        return true;
      }
      renderSites(data);
      return true;
    });
  }

  function selectSite(site) {
    state.selectedSiteId = site.id;
    state.selectedSiteName = site.name || "site";
    state.offsets.devices = 0;
    resetDeviceFilters();
    loadDeviceFilterOptions(site.id);
    loadDevices(site.id);
  }

  async function syncSite(site) {
    try {
      const result = await api("/api/v1/sites/" + encodeURIComponent(site.id) + "/sync", { method: "POST" });
      if (result && result.ok === true) {
        notify("Sync completed successfully.", "success");
      } else {
        notify("Sync finished with an error; see the site status.", "error");
      }
      await loadSites();
      if (state.selectedSiteId === site.id) {
        loadDeviceFilterOptions(site.id);
        await loadDevices(site.id);
      }
    } catch (err) {
      handleActionError(err);
    }
  }

  function hasActiveDeviceFilters() {
    const filters = state.deviceFilters;
    return !!(filters.q.trim() || filters.area_id || filters.floor_id || filters.bucket_id);
  }

  function updateDeviceFilterVisibility() {
    const bar = byId("device-filter-bar");
    if (bar) {
      bar.hidden = !state.selectedSiteId;
    }
    const bucketField = byId("device-bucket-field");
    if (bucketField) {
      bucketField.hidden = !isAdmin();
    }
    const clearButton = byId("device-clear-filters");
    if (clearButton) {
      clearButton.hidden = !hasActiveDeviceFilters();
    }
    const summary = byId("device-filter-summary");
    if (summary && !state.selectedSiteId) {
      summary.hidden = true;
    }
  }

  function clearDeviceFilterDebounce() {
    if (state.deviceFilterDebounce) {
      clearTimeout(state.deviceFilterDebounce);
      state.deviceFilterDebounce = null;
    }
  }

  function resetDeviceFilters() {
    clearDeviceFilterDebounce();
    state.deviceFilters = { q: "", area_id: "", floor_id: "", bucket_id: "" };
    const ids = ["device-search", "device-area-filter", "device-floor-filter", "device-bucket-filter"];
    ids.forEach(function (id) {
      const control = byId(id);
      if (control) {
        control.value = "";
      }
    });
    updateDeviceFilterVisibility();
  }

  function replaceFilterOptions(selectId, firstLabel, items, valueOf, labelOf) {
    const select = byId(selectId);
    if (!select) {
      return "";
    }
    const previous = select.value;
    clearNode(select);
    select.appendChild(make("option", { value: "" }, firstLabel));
    items.forEach(function (item) {
      const value = String(valueOf(item));
      if (!value) {
        return;
      }
      select.appendChild(make("option", { value: value, selected: value === previous }, labelOf(item)));
    });
    select.value = previous;
    return select.value;
  }

  async function loadDeviceFilterOptions(siteId) {
    try {
      const results = await Promise.all([
        api("/api/v1/sites/" + encodeURIComponent(siteId) + "/areas?area_limit=" + OPTION_PAGE_SIZE + "&floor_limit=" + OPTION_PAGE_SIZE),
        isAdmin() ? api("/api/v1/buckets") : Promise.resolve(null)
      ]);
      if (state.selectedSiteId !== siteId) {
        return;
      }
      const areasData = results[0];
      const bucketsData = results[1];
      if (areasData && Array.isArray(areasData.areas)) {
        const areas = areasData.areas.slice().sort(function (a, b) {
          return String(a.name || a.area_id || "").localeCompare(String(b.name || b.area_id || ""));
        });
        state.deviceFilters.area_id = replaceFilterOptions("device-area-filter", "All areas", areas, function (area) {
          return area.area_id || "";
        }, function (area) {
          return area.name || area.area_id || "Unnamed area";
        });
      }
      if (areasData && Array.isArray(areasData.floors)) {
        const floors = areasData.floors.slice().sort(function (a, b) {
          return String(a.name || a.floor_id || "").localeCompare(String(b.name || b.floor_id || ""));
        });
        state.deviceFilters.floor_id = replaceFilterOptions("device-floor-filter", "All floors", floors, function (floor) {
          return floor.floor_id || "";
        }, function (floor) {
          return floor.name || floor.floor_id || "Unnamed floor";
        });
      }
      if (isAdmin() && bucketsData && Array.isArray(bucketsData.buckets)) {
        state.buckets = bucketsData.buckets;
        state.deviceFilters.bucket_id = replaceFilterOptions("device-bucket-filter", "All buckets", bucketsData.buckets, function (bucket) {
          return bucket.id || "";
        }, function (bucket) {
          return bucketOptionLabel(bucketsData.buckets, bucket);
        });
      }
      state.deviceFilterOptionsSiteId = siteId;
      updateDeviceFilterVisibility();
    } catch (err) {
      if (err && err.status === 401) {
        await handleActionError(err);
      }
    }
  }

  function deviceFilterQueryString(siteId) {
    const params = new URLSearchParams();
    params.set("limit", String(PAGE_SIZE));
    params.set("offset", String(state.offsets.devices));
    const filters = state.deviceFilters;
    if (filters.q.trim()) {
      params.set("q", filters.q.trim());
    }
    if (filters.area_id) {
      params.set("area_id", filters.area_id);
    }
    if (filters.floor_id) {
      params.set("floor_id", filters.floor_id);
    }
    if (filters.bucket_id && isAdmin()) {
      params.set("bucket_id", filters.bucket_id);
    }
    return params.toString();
  }

  function reloadDevicesWithFilters() {
    state.offsets.devices = 0;
    updateDeviceFilterVisibility();
    if (state.selectedSiteId) {
      loadDevices(state.selectedSiteId);
    }
  }

  function renderDevices(siteId, data) {
    const items = data && Array.isArray(data.devices) ? data.devices : [];
    const list = byId("devices-list");
    const activeFilters = hasActiveDeviceFilters();
    clearNode(list);
    if (!items.length) {
      list.appendChild(make("p", { class: "status" }, activeFilters
        ? "No devices match these filters. Adjust them or use Clear filters."
        : "No devices are visible at this site."));
    } else {
      const ul = make("ul", { class: "card-list" });
      items.forEach(function (device) {
        const li = make("li", { class: "card" });
        const deviceId = String(device.device_id || "");
        const title = device.name || device.device_id || "Unnamed device";
        li.appendChild(make("h3", null, title));
        const details = [];
        if (device.device_id) {
          details.push("Device ID: " + device.device_id);
        }
        if (device.manufacturer) {
          details.push("Manufacturer: " + device.manufacturer);
        }
        if (device.model) {
          details.push("Model: " + device.model);
        }
        if (device.area_name) {
          details.push("Area: " + device.area_name);
        }
        if (device.floor_name) {
          details.push("Floor: " + device.floor_name);
        }
        if (isAdmin() && device.bucket_name) {
          details.push("Bucket: " + device.bucket_name);
        }
        if (details.length) {
          li.appendChild(make("p", { class: "meta" }, details.join(" \u00b7 ")));
        }
        const actions = make("div", { class: "actions" });
        if (isAdmin()) {
          const panel = make("div", { class: "bucket-edit-panel", hidden: true });
          const editButton = makeButton("Change bucket", "btn", async function () {
            if (!beginBusy(editButton, "Loading")) {
              return;
            }
            try {
              await openDeviceBucketEditor(panel, siteId, deviceId, title);
            } finally {
              endBusy(editButton);
            }
          });
          actions.appendChild(editButton);
          li.appendChild(actions);
          li.appendChild(panel);
        } else {
          li.appendChild(actions);
        }
        ul.appendChild(li);
      });
      list.appendChild(ul);
    }
    finishList("devices-list");
    const summary = byId("device-filter-summary");
    if (summary) {
      const total = data && typeof data.total === "number" ? data.total : items.length;
      const offset = data && typeof data.offset === "number" ? data.offset : 0;
      if (total > 0) {
        const start = offset + 1;
        const end = offset + items.length;
        summary.textContent = "Showing " + start + "\u2013" + end + " of " + total +
          (activeFilters ? " matching devices." : " devices.");
      } else {
        summary.textContent = activeFilters
          ? "No devices match the current filters."
          : "No devices are visible at this site.";
      }
      summary.hidden = false;
    }
    renderPager("devices-pager", data, items.length, "devices", function () {
      if (state.selectedSiteId) {
        loadDevices(state.selectedSiteId);
      }
    });
  }

  async function loadDevices(siteId) {
    const title = byId("devices-title");
    if (title) {
      title.textContent = state.selectedSiteName ? "Devices in " + state.selectedSiteName : "Devices";
    }
    updateDeviceFilterVisibility();
    await runListLoad("devices", "devices-list", 3, "devices-pager", async function (isCurrent) {
      const data = await api("/api/v1/sites/" + encodeURIComponent(siteId) + "/devices?" + deviceFilterQueryString(siteId));
      if (!isCurrent() || state.selectedSiteId !== siteId) {
        return true;
      }
      if (!data || !Array.isArray(data.devices)) {
        throw new Error("Unexpected response from server.");
      }
      if (await reloadIfOffsetClamped("devices", data, data.devices, function () {
        return loadDevices(siteId);
      })) {
        return true;
      }
      if (!isCurrent() || state.selectedSiteId !== siteId) {
        return true;
      }
      renderDevices(siteId, data);
      return true;
    });
  }

  function bucketNameFor(buckets, bucketId) {
    for (let i = 0; i < buckets.length; i += 1) {
      if (String(buckets[i].id) === String(bucketId)) {
        return buckets[i].name || String(bucketId);
      }
    }
    return String(bucketId);
  }

  function bucketOptionLabel(buckets, bucket) {
    const depth = Number(bucket.depth) || 1;
    let prefix = "";
    for (let i = 1; i < depth; i += 1) {
      prefix += "\u2014 ";
    }
    return prefix + (bucket.name || "Unnamed bucket");
  }

  function renderDeviceBucketEditor(panel, siteId, deviceId, deviceTitle, buckets, currentBucketId, message) {
    clearNode(panel);
    panel.hidden = false;
    const form = make("div", { class: "bucket-edit-form" });
    const field = make("div", { class: "field" });
    const labelId = "device-bucket-label-" + deviceId.replace(/[^a-zA-Z0-9_-]/g, "_");
    field.appendChild(make("label", { for: labelId }, "Bucket for " + deviceTitle));
    const select = make("select", { id: labelId, required: true });
    buckets.forEach(function (bucket) {
      const option = make("option", { value: String(bucket.id), selected: String(bucket.id) === String(currentBucketId) }, bucketOptionLabel(buckets, bucket));
      select.appendChild(option);
    });
    field.appendChild(select);
    form.appendChild(field);
    panel.appendChild(form);
    if (message) {
      panel.appendChild(make("p", { class: "status" }, message));
    }
    const actions = make("div", { class: "actions" });
    const saveButton = makeButton("Save bucket", "btn primary", function () {
      if (!beginBusy(saveButton, "Saving")) {
        return;
      }
      saveDeviceBucket(panel, siteId, deviceId, deviceTitle, buckets, select.value, saveButton);
    });
    actions.appendChild(saveButton);
    actions.appendChild(makeButton("Cancel", "btn", function () {
      clearNode(panel);
      panel.hidden = true;
    }));
    panel.appendChild(actions);
  }

  async function openDeviceBucketEditor(panel, siteId, deviceId, deviceTitle) {
    clearNode(panel);
    panel.hidden = false;
    panel.appendChild(make("p", { class: "status" }, "Loading buckets..."));
    try {
      const results = await Promise.all([
        api("/api/v1/buckets"),
        api("/api/v1/sites/" + encodeURIComponent(siteId) + "/devices/" + encodeURIComponent(deviceId) + "/bucket")
      ]);
      const buckets = results[0] && Array.isArray(results[0].buckets) ? results[0].buckets : null;
      const current = results[1];
      if (!buckets || !current) {
        throw new Error("Unexpected response from server.");
      }
      const currentId = current.bucket_id ? String(current.bucket_id) : "";
      renderDeviceBucketEditor(panel, siteId, deviceId, deviceTitle, buckets, currentId, "");
    } catch (err) {
      clearNode(panel);
      panel.hidden = false;
      panel.appendChild(make("p", { class: "status is-error" }, "Could not load buckets."));
      handleActionError(err);
    }
  }

  async function saveDeviceBucket(panel, siteId, deviceId, deviceTitle, buckets, bucketId, saveButton) {
    try {
      const basePath = "/api/v1/sites/" + encodeURIComponent(siteId) + "/devices/" + encodeURIComponent(deviceId) + "/bucket";
      await api(basePath, { method: "PUT", body: { bucket_id: bucketId } });
      const readBack = await api(basePath);
      const actual = readBack && readBack.bucket_id ? String(readBack.bucket_id) : "";
      const message = "Saved. Current bucket read back from server: " + bucketNameFor(buckets, actual) + ".";
      endBusy(saveButton);
      renderDeviceBucketEditor(panel, siteId, deviceId, deviceTitle, buckets, actual, message);
      notify("Device bucket updated and verified by read-back.", "success");
      if (state.selectedSiteId) {
        loadDevices(state.selectedSiteId);
      }
    } catch (err) {
      if (saveButton) {
        endBusy(saveButton);
      }
      handleActionError(err);
    }
  }

  async function onSiteSubmit(event) {
    event.preventDefault();
    clearNotification();
    clearFormError("site-error");
    const button = byId("site-submit");
    if (button.dataset.busy === "1") {
      return;
    }
    const name = byId("site-name").value.trim();
    const url = byId("site-url").value.trim();
    const tokenInput = byId("site-token");
    const token = tokenInput.value.trim();
    if (!name || !url || !token) {
      showFormError("site-error", "Enter site name, URL and Home Assistant token.");
      return;
    }
    if (!beginBusy(button, "Adding site")) {
      return;
    }
    try {
      await api("/api/v1/sites", {
        method: "POST",
        body: { name: name, url: url, token: token }
      });
      tokenInput.value = "";
      notify("Site created. The sync status shown in the list is read back from the server.", "success");
      byId("site-form").reset();
      setDisclosure("site-toggle", "site-form-body", false, false);
      state.offsets.sites = 0;
      await loadSites();
    } catch (err) {
      tokenInput.value = "";
      handleActionError(err);
    } finally {
      endBusy(button);
    }
  }

  function kindLabelFor(kind) {
    if (kind === "child") {
      return "Child";
    }
    if (kind === "guest") {
      return "Guest";
    }
    return "Adult";
  }

  // Account-kind saves still on their way, per user. It outlives the list, so a
  // late save can never land behind a newer one.
  const pendingKindSaves = {};

  function renderUsers(data) {
    const items = data && Array.isArray(data.users) ? data.users : [];
    const list = byId("users-list");
    clearNode(list);
    if (!items.length) {
      list.appendChild(make("p", { class: "status" }, "No users found."));
    } else {
      const ul = make("ul", { class: "card-list" });
      items.forEach(function (user) {
        const li = make("li", { class: "card" });
        const heading = user.display_name
          ? user.display_name + " (" + user.username + ")"
          : user.username;
        li.appendChild(make("h3", null, heading));
        const parts = [];
        parts.push("@" + user.username);
        parts.push(user.is_admin ? "Role: admin" : "Role: member");
        parts.push("Kind: " + kindLabelFor(user.kind));
        parts.push(user.is_active ? "Active" : "Inactive");
        if (user.created_at) {
          parts.push("Created " + shortDate(user.created_at));
        }
        parts.push(user.last_login_at ? "Last login " + shortDate(user.last_login_at) : "Never signed in");
        li.appendChild(make("p", { class: "meta" }, parts.join(" \u00b7 ")));
        const safeKey = String(user.id || "").replace(/[^a-zA-Z0-9_-]/g, "-");
        const kindSelectId = "user-kind-" + safeKey;
        const kindField = make("div", { class: "field user-kind-field" });
        kindField.appendChild(make("label", { for: kindSelectId }, "Account kind"));
        const kindSelect = make("select", { id: kindSelectId });
        [
          ["adult", "Adult"],
          ["child", "Child"],
          ["guest", "Guest"]
        ].forEach(function (option) {
          kindSelect.appendChild(make("option", { value: option[0] }, option[1]));
        });
        kindSelect.value = user.kind || "adult";
        kindField.appendChild(kindSelect);
        kindField.appendChild(make("p", { class: "hint" }, "Changing account kind signs that account's API tokens out."));
        li.appendChild(kindField);
        const actions = make("div", { class: "actions" });
        const kindButton = makeButton("Save kind", "btn", async function () {
          if (pendingKindSaves[user.id] || !beginBusy(kindButton, "Saving")) {
            return;
          }
          const nextKind = kindSelect.value;
          try {
            if (nextKind === (user.kind || "adult")) {
              notify("Account kind is already " + kindLabelFor(nextKind) + ".", "info");
              return;
            }
            pendingKindSaves[user.id] = true;
            try {
              await updateUser(
                user,
                { kind: nextKind },
                "Account kind updated to " + kindLabelFor(nextKind) + ". That account's API tokens were signed out."
              );
            } finally {
              delete pendingKindSaves[user.id];
            }
            // Redraw with the stored value and the controls enabled again.
            if (state.user && isAdmin()) {
              await loadUsers();
            }
          } finally {
            endBusy(kindButton);
          }
        });
        if (pendingKindSaves[user.id]) {
          kindSelect.disabled = true;
          kindButton.disabled = true;
        }
        actions.appendChild(kindButton);
        const activeButton = makeButton(user.is_active ? "Deactivate" : "Activate", "btn", async function () {
          if (!beginBusy(activeButton, "Updating")) {
            return;
          }
          try {
            await updateUser(user, { is_active: !user.is_active }, user.is_active ? "User deactivated." : "User activated.");
          } finally {
            endBusy(activeButton);
          }
        });
        actions.appendChild(activeButton);
        const adminButton = makeButton(user.is_admin ? "Remove admin" : "Make admin", "btn", async function () {
          if (!beginBusy(adminButton, "Updating")) {
            return;
          }
          try {
            await updateUser(user, { is_admin: !user.is_admin }, user.is_admin ? "Admin role removed." : "Admin role granted.");
          } finally {
            endBusy(adminButton);
          }
        });
        actions.appendChild(adminButton);
        actions.appendChild(makeHoldButton("Hold to delete", "btn danger", function (button) {
          return deleteUser(user, button);
        }, { ariaLabel: "Hold to delete user " + user.username, holdingLabel: "Keep holding\u2026", busyLabel: "Deleting" }));
        li.appendChild(actions);
        ul.appendChild(li);
      });
      list.appendChild(ul);
    }
    finishList("users-list");
    renderPager("users-pager", data, items.length, "users", loadUsers);
  }

  async function loadUsers() {
    await runListLoad("users", "users-list", 3, "users-pager", async function (isCurrent) {
      const offset = state.offsets.users;
      const data = await api("/api/v1/users?limit=" + PAGE_SIZE + "&offset=" + offset);
      if (!isCurrent()) {
        return true;
      }
      if (!data || !Array.isArray(data.users)) {
        throw new Error("Unexpected response from server.");
      }
      if (await reloadIfOffsetClamped("users", data, data.users, loadUsers)) {
        return true;
      }
      if (!isCurrent()) {
        return true;
      }
      renderUsers(data);
      return true;
    });
  }

  async function updateUser(user, patch, successMessage) {
    try {
      const updated = await api("/api/v1/users/" + encodeURIComponent(user.id), { method: "PATCH", body: patch });
      let roleChanged = false;
      if (state.user && updated && updated.id === state.user.id) {
        let current = updated;
        try {
          current = await api("/api/v1/auth/me");
        } catch (refreshErr) {
          if (refreshErr && refreshErr.status === 401) {
            enterLoginView("Your session has expired. Please sign in again.", "error");
            return false;
          }
          await handleActionError(refreshErr);
          return false;
        }
        const result = applySessionUser(current);
        roleChanged = result.changed && !isAdmin();
      }
      notify(roleChanged ? successMessage + " Admin controls were hidden." : successMessage, "success");
      if (roleChanged) {
        return true;
      }
      await loadUsers();
      if (state.selectedGroupId) {
        loadGroupMembers(state.selectedGroupId);
      }
      return true;
    } catch (err) {
      await handleActionError(err);
      return false;
    }
  }

  async function deleteUser(user, button) {
    const card = button ? button.closest(".card") : null;
    try {
      await api("/api/v1/users/" + encodeURIComponent(user.id), { method: "DELETE" });
      if (card) {
        await collapseCard(card);
      }
      notify("User deleted.", "success");
      state.offsets.users = 0;
      await loadUsers();
      await loadGroups();
      if (state.selectedGroupId) {
        loadGroupMembers(state.selectedGroupId);
      }
    } catch (err) {
      handleActionError(err);
    } finally {
      if (button) {
        endBusy(button);
      }
    }
  }

  async function onUserSubmit(event) {
    event.preventDefault();
    clearNotification();
    clearFormError("user-error");
    const button = byId("user-submit");
    if (button.dataset.busy === "1") {
      return;
    }
    const username = byId("user-username").value.trim();
    const displayName = byId("user-display-name").value.trim();
    const passwordInput = byId("user-password");
    const password = passwordInput.value;
    const adminFlag = byId("user-is-admin").checked;
    const kindControl = byId("user-kind");
    const kind = kindControl && (kindControl.value === "child" || kindControl.value === "guest")
      ? kindControl.value
      : "adult";
    if (!username || !password) {
      showFormError("user-error", "Enter username and password.");
      return;
    }
    const body = { username: username, password: password, is_admin: adminFlag, kind: kind };
    if (displayName) {
      body.display_name = displayName;
    }
    if (!beginBusy(button, "Creating user")) {
      return;
    }
    try {
      await api("/api/v1/users", { method: "POST", body: body });
      notify("User created.", "success");
      byId("user-form").reset();
      setDisclosure("user-toggle", "user-form-body", false, false);
      state.offsets.users = 0;
      await loadUsers();
      await loadGroups();
    } catch (err) {
      handleActionError(err);
    } finally {
      passwordInput.value = "";
      endBusy(button);
    }
  }

  function renderGroups(data) {
    const items = data && Array.isArray(data.groups) ? data.groups : [];
    const list = byId("groups-list");
    clearNode(list);
    if (!items.length) {
      list.appendChild(make("p", { class: "status" }, "No groups exist yet."));
    } else {
      const ul = make("ul", { class: "card-list" });
      items.forEach(function (group) {
        const li = make("li", { class: "card" });
        li.appendChild(make("h3", null, group.name || "Unnamed group"));
        const parts = [];
        if (group.description) {
          parts.push(group.description);
        }
        parts.push("Members: " + (typeof group.member_count === "number" ? group.member_count : 0));
        li.appendChild(make("p", { class: "meta" }, parts.join(" \u00b7 ")));
        const actions = make("div", { class: "actions" });
        actions.appendChild(makeButton("Manage members", "btn", function () {
          selectGroup(group);
        }));
        actions.appendChild(makeHoldButton("Hold to delete", "btn danger", function (button) {
          return deleteGroup(group, button);
        }, { ariaLabel: "Hold to delete group " + (group.name || "unnamed"), holdingLabel: "Keep holding\u2026", busyLabel: "Deleting" }));
        li.appendChild(actions);
        ul.appendChild(li);
      });
      list.appendChild(ul);
    }
    finishList("groups-list");
    renderPager("groups-pager", data, items.length, "groups", loadGroups);
  }

  async function loadGroups() {
    await runListLoad("groups", "groups-list", 2, "groups-pager", async function (isCurrent) {
      const offset = state.offsets.groups;
      const data = await api("/api/v1/groups?limit=" + PAGE_SIZE + "&offset=" + offset);
      if (!isCurrent()) {
        return true;
      }
      if (!data || !Array.isArray(data.groups)) {
        throw new Error("Unexpected response from server.");
      }
      if (await reloadIfOffsetClamped("groups", data, data.groups, loadGroups)) {
        return true;
      }
      if (!isCurrent()) {
        return true;
      }
      renderGroups(data);
      return true;
    });
  }

  async function loadUsersAndGroups() {
    await loadUsers();
    if (!state.user) {
      return;
    }
    await loadGroups();
    if (!state.user) {
      return;
    }
    if (state.selectedGroupId) {
      loadGroupMembers(state.selectedGroupId);
    }
  }

  async function onGroupSubmit(event) {
    event.preventDefault();
    clearNotification();
    clearFormError("group-error");
    const button = byId("group-submit");
    if (button.dataset.busy === "1") {
      return;
    }
    const name = byId("group-name").value.trim();
    const description = byId("group-description").value.trim();
    if (!name) {
      showFormError("group-error", "Enter a group name.");
      return;
    }
    const body = { name: name };
    if (description) {
      body.description = description;
    }
    if (!beginBusy(button, "Creating group")) {
      return;
    }
    try {
      await api("/api/v1/groups", { method: "POST", body: body });
      notify("Group created.", "success");
      byId("group-form").reset();
      setDisclosure("group-toggle", "group-form-body", false, false);
      state.offsets.groups = 0;
      await loadGroups();
    } catch (err) {
      handleActionError(err);
    } finally {
      endBusy(button);
    }
  }

  function selectGroup(group) {
    state.selectedGroupId = group.id;
    state.selectedGroupName = group.name || "group";
    const panel = byId("group-members-panel");
    if (panel) {
      panel.hidden = false;
    }
    const title = byId("group-members-title");
    if (title) {
      title.textContent = "Members of " + state.selectedGroupName;
    }
    byId("add-member-ack").checked = false;
    loadGroupMembers(group.id);
  }

  function renderGroupMembers(groupId, members, users) {
    const list = byId("group-members-list");
    clearNode(list);
    const memberIds = {};
    members.forEach(function (member) {
      memberIds[String(member.id)] = true;
    });
    if (!members.length) {
      list.appendChild(make("p", { class: "status" }, "No members in this group."));
    } else {
      const ul = make("ul", { class: "card-list" });
      members.forEach(function (member) {
        const li = make("li", { class: "card compact-card" });
        const label = member.display_name
          ? member.display_name + " (" + member.username + ")"
          : member.username;
        li.appendChild(make("h3", null, label));
        const parts = [];
        parts.push(member.is_admin ? "admin" : "member");
        parts.push(member.is_active ? "active" : "inactive");
        li.appendChild(make("p", { class: "meta" }, parts.join(" \u00b7 ")));
        const actions = make("div", { class: "actions" });
        actions.appendChild(makeHoldButton("Hold to remove", "btn danger", function (button) {
          return removeGroupMember(groupId, member, button);
        }, { ariaLabel: "Hold to remove " + label + " from group", holdingLabel: "Keep holding\u2026", busyLabel: "Removing" }));
        li.appendChild(actions);
        ul.appendChild(li);
      });
      list.appendChild(ul);
    }
    finishList("group-members-list");

    const select = byId("add-member-user");
    clearNode(select);
    const candidates = users.filter(function (user) {
      return !memberIds[String(user.id)];
    });
    if (!candidates.length) {
      select.appendChild(make("option", { value: "" }, "No users available to add"));
      byId("add-member-submit").disabled = true;
      return;
    }
    byId("add-member-submit").disabled = false;
    select.appendChild(make("option", { value: "" }, "Select a user"));
    candidates.forEach(function (user) {
      let text = user.username;
      if (user.display_name) {
        text += " (" + user.display_name + ")";
      }
      if (!user.is_active) {
        text += " [inactive]";
      }
      select.appendChild(make("option", { value: String(user.id) }, text));
    });
  }

  async function loadGroupMembers(groupId) {
    await runListLoad("groupMembers", "group-members-list", 2, null, async function (isCurrent) {
      const results = await Promise.all([
        fetchAll("/api/v1/groups/" + encodeURIComponent(groupId) + "/members", "members"),
        fetchAll("/api/v1/users", "users")
      ]);
      if (!isCurrent() || state.selectedGroupId !== groupId) {
        return true;
      }
      renderGroupMembers(groupId, results[0], results[1]);
      return true;
    });
  }

  async function onAddMemberSubmit(event) {
    event.preventDefault();
    clearNotification();
    clearFormError("add-member-error");
    const groupId = state.selectedGroupId;
    if (!groupId) {
      return;
    }
    const button = byId("add-member-submit");
    if (button.dataset.busy === "1") {
      return;
    }
    const userId = byId("add-member-user").value;
    if (!userId) {
      showFormError("add-member-error", "Select a user to add.");
      return;
    }
    const acknowledge = byId("add-member-ack").checked;
    if (!beginBusy(button, "Adding member")) {
      return;
    }
    try {
      await api("/api/v1/groups/" + encodeURIComponent(groupId) + "/members/" + encodeURIComponent(userId), {
        method: "PUT",
        body: { acknowledge_data_disclosure: acknowledge }
      });
      notify("Member added. Member list read back from server.", "success");
      byId("add-member-ack").checked = false;
      await loadGroupMembers(groupId);
      await loadGroups();
    } catch (err) {
      handleActionError(err);
    } finally {
      endBusy(button);
      const select = byId("add-member-user");
      button.disabled = !select || select.options.length <= 1;
    }
  }

  async function removeGroupMember(groupId, member, button) {
    const card = button ? button.closest(".card") : null;
    try {
      await api("/api/v1/groups/" + encodeURIComponent(groupId) + "/members/" + encodeURIComponent(member.id), {
        method: "DELETE"
      });
      if (card) {
        await collapseCard(card);
      }
      notify("Member removed.", "success");
      await loadGroupMembers(groupId);
      await loadGroups();
    } catch (err) {
      handleActionError(err);
    } finally {
      if (button) {
        endBusy(button);
      }
    }
  }

  async function deleteGroup(group, button) {
    const card = button ? button.closest(".card") : null;
    try {
      await api("/api/v1/groups/" + encodeURIComponent(group.id), { method: "DELETE" });
      if (card) {
        await collapseCard(card);
      }
      notify("Group deleted.", "success");
      if (state.selectedGroupId === group.id) {
        state.selectedGroupId = null;
        state.selectedGroupName = "";
        const panel = byId("group-members-panel");
        if (panel) {
          panel.hidden = true;
        }
        clearNode(byId("group-members-list"));
      }
      state.offsets.groups = 0;
      await loadGroups();
    } catch (err) {
      handleActionError(err);
    } finally {
      if (button) {
        endBusy(button);
      }
    }
  }

  function deleteSelectedGroup(button) {
    const groupId = state.selectedGroupId;
    if (!groupId) {
      if (button) {
        endBusy(button);
      }
      return;
    }
    deleteGroup({ id: groupId, name: state.selectedGroupName || "this group" }, button);
  }

  function populateTokenUserSelect(users, preserveValue) {
    const select = byId("token-user");
    clearNode(select);
    select.appendChild(make("option", { value: "" }, "Select a user"));
    users.forEach(function (user) {
      let text = user.username;
      if (user.display_name) {
        text += " (" + user.display_name + ")";
      }
      if (user.is_admin) {
        text += " [admin]";
      }
      if (!user.is_active) {
        text += " [inactive]";
      }
      select.appendChild(make("option", { value: String(user.id) }, text));
    });
    if (preserveValue) {
      for (let i = 0; i < select.options.length; i += 1) {
        if (select.options[i].value === preserveValue) {
          select.value = preserveValue;
          break;
        }
      }
    }
  }

  function usernameFor(users, userId) {
    for (let i = 0; i < users.length; i += 1) {
      if (String(users[i].id) === String(userId)) {
        return users[i].username;
      }
    }
    return String(userId);
  }

  function renderTokens(data, users) {
    const items = data && Array.isArray(data.tokens) ? data.tokens : [];
    const list = byId("tokens-list");
    clearNode(list);
    if (!items.length) {
      list.appendChild(make("p", { class: "status" }, "No API tokens exist yet."));
    } else {
      const ul = make("ul", { class: "card-list" });
      items.forEach(function (token) {
        const li = make("li", { class: "card" });
        li.appendChild(make("h3", null, token.name || "Unnamed token"));
        const parts = [];
        parts.push("Owner: " + usernameFor(users, token.user_id));
        parts.push("Scopes: " + (Array.isArray(token.scopes) ? token.scopes.join(", ") : ""));
        if (token.created_at) {
          parts.push("Created " + shortDate(token.created_at));
        }
        parts.push(token.last_used_at ? "Last used " + shortDate(token.last_used_at) : "Never used");
        if (token.revoked_at) {
          parts.push("Revoked: " + token.revoked_at);
        }
        li.appendChild(make("p", { class: "meta" }, parts.join(" \u00b7 ")));
        li.appendChild(make("p", { class: "meta" }, "Token ID: " + token.id));
        if (!token.revoked_at) {
          const actions = make("div", { class: "actions" });
          actions.appendChild(makeHoldButton("Hold to revoke", "btn danger", function (button) {
            return revokeToken(token, button);
          }, { ariaLabel: "Hold to revoke token " + (token.name || "unnamed"), holdingLabel: "Keep holding\u2026", busyLabel: "Revoking" }));
          li.appendChild(actions);
        }
        ul.appendChild(li);
      });
      list.appendChild(ul);
    }
    finishList("tokens-list");
    renderPager("tokens-pager", data, items.length, "tokens", loadTokens);
  }

  async function loadTokens() {
    await runListLoad("tokens", "tokens-list", 3, "tokens-pager", async function (isCurrent) {
      const offset = state.offsets.tokens;
      const results = await Promise.all([
        api("/api/v1/api-tokens?limit=" + PAGE_SIZE + "&offset=" + offset),
        fetchAll("/api/v1/users", "users")
      ]);
      if (!isCurrent()) {
        return true;
      }
      const data = results[0];
      const users = results[1];
      if (!data || !Array.isArray(data.tokens)) {
        throw new Error("Unexpected response from server.");
      }
      if (await reloadIfOffsetClamped("tokens", data, data.tokens, loadTokens)) {
        return true;
      }
      if (!isCurrent()) {
        return true;
      }
      state.tokenUsers = users;
      const select = byId("token-user");
      const previous = select ? select.value : "";
      populateTokenUserSelect(users, previous);
      renderTokens(data, users);
      return true;
    });
  }

  async function onTokenSubmit(event) {
    event.preventDefault();
    clearNotification();
    clearFormError("token-error");
    const button = byId("token-submit");
    if (button.dataset.busy === "1") {
      return;
    }
    const userId = byId("token-user").value;
    const name = byId("token-name").value.trim();
    const scopes = [];
    if (byId("scope-read").checked) {
      scopes.push("read:inventory");
    }
    if (byId("scope-write").checked) {
      scopes.push("write:dashboards");
    }
    if (byId("scope-write-buckets") && byId("scope-write-buckets").checked) {
      scopes.push("write:buckets");
    }
    if (!userId) {
      showFormError("token-error", "Select a token owner.");
      return;
    }
    if (!name) {
      showFormError("token-error", "Enter a token name.");
      return;
    }
    if (!scopes.length) {
      showFormError("token-error", "Select at least one scope.");
      return;
    }
    if (!beginBusy(button, "Creating token")) {
      return;
    }
    try {
      const created = await api("/api/v1/api-tokens", {
        method: "POST",
        body: { user_id: userId, name: name, scopes: scopes }
      });
      clearTokenReveal();
      if (created && typeof created.token === "string") {
        byId("new-token-field").value = created.token;
        byId("token-reveal").hidden = false;
        byId("copy-status").textContent = "";
        notify("API token created. Copy it now; it will not be shown again.", "success");
      } else {
        notify("Token created, but no plaintext token was returned.", "error");
      }
      byId("token-form").reset();
      setDisclosure("token-toggle", "token-form-body", false, false);
      await loadTokens();
    } catch (err) {
      handleActionError(err);
    } finally {
      endBusy(button);
    }
  }

  async function revokeToken(token, button) {
    const card = button ? button.closest(".card") : null;
    try {
      await api("/api/v1/api-tokens/" + encodeURIComponent(token.id), { method: "DELETE" });
      if (card) {
        await collapseCard(card);
      }
      notify("Token revoked. Token list read back from server.", "success");
      await loadTokens();
    } catch (err) {
      handleActionError(err);
    } finally {
      if (button) {
        endBusy(button);
      }
    }
  }

  async function onCopyToken(event) {
    const button = event && event.currentTarget ? event.currentTarget : byId("copy-token-btn");
    const field = byId("new-token-field");
    const status = byId("copy-status");
    if (!beginBusy(button, "Copying")) {
      return;
    }
    try {
      const value = field.value;
      if (!value) {
        status.textContent = "No token to copy.";
        return;
      }
      try {
        if (navigator.clipboard && typeof navigator.clipboard.writeText === "function") {
          await navigator.clipboard.writeText(value);
          status.textContent = "Token copied to clipboard.";
        } else {
          field.focus();
          field.select();
          status.textContent = "Clipboard unavailable; the token is selected in the field, copy it manually.";
        }
      } catch (err) {
        field.focus();
        field.select();
        status.textContent = "Copy failed; the token is selected in the field, copy it manually.";
      }
    } finally {
      endBusy(button);
    }
  }

  async function onPasswordSubmit(event) {
    event.preventDefault();
    clearNotification();
    clearFormError("password-error");
    const button = byId("password-submit");
    if (button.dataset.busy === "1") {
      return;
    }
    const currentInput = byId("password-current");
    const newInput = byId("password-new");
    const confirmInput = byId("password-confirm");
    const currentPassword = currentInput.value;
    const newPassword = newInput.value;
    const confirmPassword = confirmInput.value;
    if (!currentPassword || !newPassword) {
      showFormError("password-error", "Enter your current and new password.");
      return;
    }
    if (newPassword !== confirmPassword) {
      showFormError("password-error", "New passwords do not match.");
      return;
    }
    if (!beginBusy(button, "Changing password")) {
      return;
    }
    try {
      await api("/api/v1/auth/password", {
        method: "POST",
        body: { current_password: currentPassword, new_password: newPassword }
      });
      notify("Password changed. Other sessions and your API tokens were revoked.", "success");
      byId("password-form").reset();
    } catch (err) {
      if (err && err.status === 401 && err.message && err.message.indexOf("current password") !== -1) {
        showFormError("password-error", err.message);
      } else {
        handleActionError(err);
      }
    } finally {
      currentInput.value = "";
      newInput.value = "";
      confirmInput.value = "";
      endBusy(button);
    }
  }

  async function onLogout() {
    const button = byId("logout-btn");
    if (!beginBusy(button, "Signing out")) {
      return;
    }
    clearTokenReveal();
    if (cameraUi() && typeof cameraUi().onLogoutStarted === "function") {
      cameraUi().onLogoutStarted();
    }
    try {
      await api("/api/v1/auth/logout", { method: "POST" });
      enterLoginView("Signed out.", "info");
    } catch (err) {
      if (err && err.status === 401) {
        enterLoginView("Signed out.", "info");
      } else {
        if (cameraUi() && state.activePage === "cameras" && typeof cameraUi().onPageChange === "function") {
          cameraUi().onPageChange("cameras");
        }
        notify(err && err.message ? err.message : "Sign out failed.", "error");
      }
    } finally {
      endBusy(button);
    }
  }

  async function onLogin(event) {
    event.preventDefault();
    clearNotification();
    clearFormError("login-error");
    const button = byId("login-submit");
    if (button.dataset.busy === "1") {
      return;
    }
    const username = byId("login-username").value.trim();
    const passwordInput = byId("login-password");
    const password = passwordInput.value;
    if (!username || !password) {
      showFormError("login-error", "Enter your username and password.");
      return;
    }
    if (!beginBusy(button, "Signing in")) {
      return;
    }
    try {
      await api("/api/v1/auth/login", {
        method: "POST",
        body: { username: username, password: password }
      });
      passwordInput.value = "";
      const user = await api("/api/v1/auth/me");
      state.user = user;
      enterApp();
    } catch (err) {
      const message = err && err.message ? err.message : "Sign in failed.";
      passwordInput.value = "";
      showFormError("login-error", message);
    } finally {
      endBusy(button);
    }
  }

  async function onSetupSubmit(event) {
    event.preventDefault();
    clearNotification();
    clearFormError("setup-error");
    const button = byId("setup-submit");
    if (button.dataset.busy === "1") {
      return;
    }
    const username = byId("setup-username").value.trim();
    const passwordInput = byId("setup-password");
    const confirmInput = byId("setup-confirm");
    const password = passwordInput.value;
    const confirm = confirmInput.value;
    if (!username || !password || !confirm) {
      showFormError("setup-error", "Enter a username and both password fields.");
      return;
    }
    if (password !== confirm) {
      confirmInput.value = "";
      showFormError("setup-error", "Passwords do not match.");
      return;
    }
    if (!beginBusy(button, "Creating administrator")) {
      return;
    }
    try {
      await api("/api/v1/setup/admin", {
        method: "POST",
        body: { username: username, password: password }
      });
      passwordInput.value = "";
      confirmInput.value = "";
      try {
        await api("/api/v1/auth/login", {
          method: "POST",
          body: { username: username, password: password }
        });
        const user = await api("/api/v1/auth/me");
        state.user = user;
        enterApp();
      } catch (loginErr) {
        enterLoginView("Administrator created. Sign in to continue.", "info");
      }
    } catch (err) {
      if (err && err.status === 409) {
        passwordInput.value = "";
        confirmInput.value = "";
        enterLoginView("Setup has already been completed. Sign in with the administrator account.", "error");
        return;
      }
      const message = err && err.message ? err.message : "Setup failed.";
      passwordInput.value = "";
      confirmInput.value = "";
      showFormError("setup-error", message);
    } finally {
      endBusy(button);
    }
  }

  function sanitizeSettingsTab(tab) {
    if ((tab === "dashboards" || tab === "buckets" || tab === "users" || tab === "cameras" || tab === "tokens") && !isAdmin()) {
      return "sites";
    }
    if (SETTINGS_TABS.indexOf(tab) === -1) {
      return "sites";
    }
    return tab;
  }

  function updateSettingsTabs() {
    let activeTabButton = null;
    document.querySelectorAll(".nav-tab").forEach(function (button) {
      const active = button.getAttribute("data-settings-tab") === state.settingsTab;
      button.classList.toggle("is-active", active);
      button.setAttribute("aria-selected", active ? "true" : "false");
      button.tabIndex = active ? 0 : -1;
      if (active) {
        activeTabButton = button;
      }
    });
    SETTINGS_TABS.forEach(function (name) {
      const section = byId("section-" + name);
      if (section) {
        section.hidden = name !== state.settingsTab;
      }
    });
    return activeTabButton;
  }

  function orderedBuckets(buckets) {
    const sorted = buckets.slice().sort(function (a, b) {
      return String(a.name || "").toLowerCase().localeCompare(String(b.name || "").toLowerCase()) || String(a.id).localeCompare(String(b.id));
    });
    const byId = {};
    const children = {};
    const roots = [];
    sorted.forEach(function (bucket) {
      byId[String(bucket.id)] = bucket;
      children[String(bucket.id)] = [];
    });
    sorted.forEach(function (bucket) {
      const parent = bucket.parent_id ? String(bucket.parent_id) : "";
      if (parent && byId[parent] && parent !== String(bucket.id)) {
        children[parent].push(bucket);
      } else {
        roots.push(bucket);
      }
    });
    const ordered = [];
    const seen = {};
    const walk = function (bucket, depth) {
      const id = String(bucket.id);
      if (seen[id]) {
        return;
      }
      seen[id] = true;
      ordered.push({ bucket: bucket, depth: depth });
      const kids = children[id] || [];
      kids.forEach(function (kid) {
        walk(kid, depth + 1);
      });
    };
    roots.forEach(function (bucket) {
      walk(bucket, 1);
    });
    sorted.forEach(function (bucket) {
      if (!seen[String(bucket.id)]) {
        walk(bucket, 1);
      }
    });
    return ordered;
  }

  function bucketUserName(userId) {
    for (let i = 0; i < state.bucketUsers.length; i += 1) {
      if (String(state.bucketUsers[i].id) === String(userId)) {
        return state.bucketUsers[i].username || String(userId);
      }
    }
    return String(userId);
  }

  function bucketGroupName(groupId) {
    for (let i = 0; i < state.bucketGroups.length; i += 1) {
      if (String(state.bucketGroups[i].id) === String(groupId)) {
        return state.bucketGroups[i].name || String(groupId);
      }
    }
    return String(groupId);
  }

  function populateBucketParentSelect() {
    const select = byId("bucket-parent");
    if (!select) {
      return;
    }
    const previous = select.value;
    clearNode(select);
    select.appendChild(make("option", { value: "" }, "No parent (top level)"));
    orderedBuckets(state.buckets).forEach(function (item) {
      select.appendChild(make("option", { value: String(item.bucket.id) }, bucketOptionLabel(state.buckets, item.bucket)));
    });
    select.value = previous || "";
    if (select.value !== (previous || "")) {
      select.value = "";
    }
  }

  function bucketExcludedParentIds(buckets, bucketId) {
    const excluded = {};
    excluded[String(bucketId)] = true;
    let changed = true;
    while (changed) {
      changed = false;
      buckets.forEach(function (bucket) {
        if (bucket.parent_id && excluded[String(bucket.parent_id)] && !excluded[String(bucket.id)]) {
          excluded[String(bucket.id)] = true;
          changed = true;
        }
      });
    }
    return excluded;
  }

  function renderBuckets() {
    const list = byId("buckets-list");
    clearNode(list);
    const ordered = orderedBuckets(state.buckets);
    if (!ordered.length) {
      list.appendChild(make("p", { class: "status" }, "No buckets found."));
      return;
    }
    const ul = make("ul", { class: "card-list" });
    ordered.forEach(function (item) {
      const bucket = item.bucket;
      const bucketId = String(bucket.id || "");
      const li = make("li", { class: "card bucket-card bucket-depth-" + Math.min(Math.max(item.depth, 1), 8) });
      li.appendChild(make("h3", null, (bucket.name || "Unnamed bucket") + (bucket.is_system ? " (system)" : "")));
      const meta = ["Devices: " + (Number(bucket.device_count) || 0), "Child buckets: " + (Number(bucket.child_count) || 0)];
      li.appendChild(make("p", { class: "meta" }, meta.join(" \u00b7 ")));

      const roles = Array.isArray(bucket.roles) ? bucket.roles : [];
      const rolesBox = make("div", { class: "bucket-roles" });
      rolesBox.appendChild(make("h4", null, "Users"));
      if (!roles.length) {
        rolesBox.appendChild(make("p", { class: "muted" }, "No user has access to this bucket."));
      } else {
        roles.forEach(function (assignment) {
          const row = make("div", { class: "bucket-role-row" });
          row.appendChild(make("span", null, bucketUserName(assignment.user_id) + " (" + assignment.role + ")"));
          const removeButton = makeButton("Remove role", "btn", async function () {
            if (!beginBusy(removeButton, "Removing")) {
              return;
            }
            try {
              await api("/api/v1/buckets/" + encodeURIComponent(bucketId) + "/users/" + encodeURIComponent(assignment.user_id), { method: "DELETE" });
              await refreshBucketsFromServer();
              notify("Role removed and verified by read-back.", "success");
            } catch (err) {
              endBusy(removeButton);
              handleActionError(err);
            }
          }, { "aria-label": "Remove role from " + bucketUserName(assignment.user_id) + " on " + (bucket.name || "bucket") });
          row.appendChild(removeButton);
          rolesBox.appendChild(row);
        });
      }
      const roleForm = make("div", { class: "bucket-role-form" });
      if (!state.bucketUsers.length) {
        rolesBox.appendChild(make("p", { class: "muted" }, "No users exist yet."));
      } else {
        const userField = make("div", { class: "field" });
        const userSelectId = "bucket-role-user-" + bucketId.replace(/[^a-zA-Z0-9_-]/g, "_");
        userField.appendChild(make("label", { for: userSelectId }, "User"));
        const userSelect = make("select", { id: userSelectId, required: true });
        state.bucketUsers.forEach(function (account) {
          const option = make("option", { value: String(account.id) }, (account.username || String(account.id)) + (account.is_active ? "" : " (inactive)") + (account.is_admin ? " (admin)" : ""));
          userSelect.appendChild(option);
        });
        userField.appendChild(userSelect);
        roleForm.appendChild(userField);
        const roleField = make("div", { class: "field" });
        const roleSelectId = "bucket-role-role-" + bucketId.replace(/[^a-zA-Z0-9_-]/g, "_");
        roleField.appendChild(make("label", { for: roleSelectId }, "Role"));
        const roleSelect = make("select", { id: roleSelectId, required: true });
        roleSelect.appendChild(make("option", { value: "viewer" }, "viewer (see only)"));
        roleSelect.appendChild(make("option", { value: "interacter" }, "interacter (see and control)"));
        roleField.appendChild(roleSelect);
        roleForm.appendChild(roleField);
        const saveRole = makeButton("Save role", "btn", async function () {
          if (!beginBusy(saveRole, "Saving")) {
            return;
          }
          try {
            const userId = userSelect.value;
            const role = roleSelect.value;
            await api("/api/v1/buckets/" + encodeURIComponent(bucketId) + "/users/" + encodeURIComponent(userId), { method: "PUT", body: { role: role } });
            const buckets = await refreshBucketsFromServer();
            let found = false;
            buckets.forEach(function (entry) {
              if (String(entry.id) !== bucketId) {
                return;
              }
              (entry.roles || []).forEach(function (entryRole) {
                if (String(entryRole.user_id) === String(userId) && entryRole.role === role) {
                  found = true;
                }
              });
            });
            if (!found) {
              throw new Error("Saved role was not returned by read-back.");
            }
            notify("Role saved and verified by read-back.", "success");
          } catch (err) {
            endBusy(saveRole);
            handleActionError(err);
          }
        });
        roleForm.appendChild(saveRole);
        rolesBox.appendChild(roleForm);
      }

      const groupRoles = Array.isArray(bucket.group_roles) ? bucket.group_roles : [];
      rolesBox.appendChild(make("h4", null, "Groups"));
      if (!groupRoles.length) {
        rolesBox.appendChild(make("p", { class: "muted" }, "No group has access to this bucket."));
      } else {
        groupRoles.forEach(function (assignment) {
          const row = make("div", { class: "bucket-role-row" });
          const groupLabel = (assignment.name || bucketGroupName(assignment.group_id)) + " (" + assignment.role + ")";
          row.appendChild(make("span", null, groupLabel));
          const removeButton = makeButton("Remove role", "btn", async function () {
            if (!beginBusy(removeButton, "Removing")) {
              return;
            }
            try {
              await api("/api/v1/buckets/" + encodeURIComponent(bucketId) + "/groups/" + encodeURIComponent(assignment.group_id), { method: "DELETE" });
              const buckets = await refreshBucketsFromServer();
              let stillPresent = false;
              buckets.forEach(function (entry) {
                if (String(entry.id) !== bucketId) {
                  return;
                }
                (entry.group_roles || []).forEach(function (entryRole) {
                  if (String(entryRole.group_id) === String(assignment.group_id)) {
                    stillPresent = true;
                  }
                });
              });
              if (stillPresent) {
                throw new Error("Removed group role was still returned by read-back.");
              }
              notify("Group role removed and verified by read-back.", "success");
            } catch (err) {
              endBusy(removeButton);
              handleActionError(err);
            }
          }, { "aria-label": "Remove group role from " + (assignment.name || bucketGroupName(assignment.group_id)) + " on " + (bucket.name || "bucket") });
          row.appendChild(removeButton);
          rolesBox.appendChild(row);
        });
      }
      if (!state.bucketGroups.length) {
        rolesBox.appendChild(make("p", { class: "muted" }, "No groups exist yet."));
      } else {
        const groupRoleForm = make("div", { class: "bucket-role-form" });
        const groupField = make("div", { class: "field" });
        const groupSelectId = "bucket-group-role-group-" + bucketId.replace(/[^a-zA-Z0-9_-]/g, "_");
        groupField.appendChild(make("label", { for: groupSelectId }, "Group"));
        const groupSelect = make("select", { id: groupSelectId, required: true });
        state.bucketGroups.forEach(function (group) {
          groupSelect.appendChild(make("option", { value: String(group.id) }, group.name || String(group.id)));
        });
        groupField.appendChild(groupSelect);
        groupRoleForm.appendChild(groupField);
        const groupRoleField = make("div", { class: "field" });
        const groupRoleSelectId = "bucket-group-role-role-" + bucketId.replace(/[^a-zA-Z0-9_-]/g, "_");
        groupRoleField.appendChild(make("label", { for: groupRoleSelectId }, "Group role"));
        const groupRoleSelect = make("select", { id: groupRoleSelectId, required: true });
        groupRoleSelect.appendChild(make("option", { value: "viewer" }, "viewer (see only)"));
        groupRoleSelect.appendChild(make("option", { value: "interacter" }, "interacter (see and control)"));
        groupRoleField.appendChild(groupRoleSelect);
        groupRoleForm.appendChild(groupRoleField);
        const saveGroupRole = makeButton("Save group role", "btn", async function () {
          if (!beginBusy(saveGroupRole, "Saving")) {
            return;
          }
          try {
            const groupId = groupSelect.value;
            const role = groupRoleSelect.value;
            await api("/api/v1/buckets/" + encodeURIComponent(bucketId) + "/groups/" + encodeURIComponent(groupId), { method: "PUT", body: { role: role } });
            const buckets = await refreshBucketsFromServer();
            let found = false;
            buckets.forEach(function (entry) {
              if (String(entry.id) !== bucketId) {
                return;
              }
              (entry.group_roles || []).forEach(function (entryRole) {
                if (String(entryRole.group_id) === String(groupId) && entryRole.role === role) {
                  found = true;
                }
              });
            });
            if (!found) {
              throw new Error("Saved group role was not returned by read-back.");
            }
            notify("Group role saved and verified by read-back.", "success");
          } catch (err) {
            endBusy(saveGroupRole);
            handleActionError(err);
          }
        });
        groupRoleForm.appendChild(saveGroupRole);
        rolesBox.appendChild(groupRoleForm);
      }
      li.appendChild(rolesBox);

      const actions = make("div", { class: "actions" });
      if (!bucket.is_system) {
        const editPanel = make("div", { class: "bucket-edit-panel", hidden: true });
        const editButton = makeButton("Edit bucket", "btn", function () {
          if (editPanel.hidden) {
            renderBucketEditPanel(editPanel, bucket);
            editPanel.hidden = false;
          } else {
            clearNode(editPanel);
            editPanel.hidden = true;
          }
        });
        actions.appendChild(editButton);
        actions.appendChild(makeHoldButton("Hold to delete", "btn danger", function (button) {
          return deleteBucket(bucket, button);
        }, { ariaLabel: "Hold to delete bucket " + (bucket.name || "bucket"), holdingLabel: "Keep holding\u2026", busyLabel: "Deleting" }));
        li.appendChild(actions);
        li.appendChild(editPanel);
      } else {
        li.appendChild(actions);
      }
      ul.appendChild(li);
    });
    list.appendChild(ul);
  }

  function renderBucketEditPanel(panel, bucket) {
    clearNode(panel);
    panel.hidden = false;
    const bucketId = String(bucket.id);
    const form = make("div", { class: "bucket-edit-form" });
    const nameField = make("div", { class: "field" });
    const nameId = "bucket-edit-name-" + bucketId.replace(/[^a-zA-Z0-9_-]/g, "_");
    nameField.appendChild(make("label", { for: nameId }, "Bucket name"));
    const nameInput = make("input", { id: nameId, type: "text", maxlength: "80", value: bucket.name || "", required: true });
    nameField.appendChild(nameInput);
    form.appendChild(nameField);
    const parentField = make("div", { class: "field" });
    const parentId = "bucket-edit-parent-" + bucketId.replace(/[^a-zA-Z0-9_-]/g, "_");
    parentField.appendChild(make("label", { for: parentId }, "Parent bucket"));
    const parentSelect = make("select", { id: parentId });
    parentSelect.appendChild(make("option", { value: "" }, "No parent (top level)"));
    const excluded = bucketExcludedParentIds(state.buckets, bucketId);
    orderedBuckets(state.buckets).forEach(function (item) {
      if (excluded[String(item.bucket.id)]) {
        return;
      }
      parentSelect.appendChild(make("option", { value: String(item.bucket.id), selected: String(item.bucket.id) === String(bucket.parent_id || "") }, bucketOptionLabel(state.buckets, item.bucket)));
    });
    parentField.appendChild(parentSelect);
    form.appendChild(parentField);
    panel.appendChild(form);
    const actions = make("div", { class: "actions" });
    const saveButton = makeButton("Save bucket", "btn primary", async function () {
      if (!beginBusy(saveButton, "Saving")) {
        return;
      }
      try {
        const name = nameInput.value.trim();
        if (!name) {
          throw new Error("Enter a bucket name.");
        }
        const body = { name: name };
        if (parentSelect.value) {
          body.parent_id = parentSelect.value;
        } else {
          body.clear_parent = true;
        }
        await api("/api/v1/buckets/" + encodeURIComponent(bucketId), { method: "PATCH", body: body });
        const buckets = await refreshBucketsFromServer();
        let verified = false;
        buckets.forEach(function (entry) {
          if (String(entry.id) === bucketId && entry.name === name && String(entry.parent_id || "") === String(parentSelect.value || "")) {
            verified = true;
          }
        });
        if (!verified) {
          throw new Error("Saved bucket was not returned by read-back.");
        }
        notify("Bucket updated and verified by read-back.", "success");
      } catch (err) {
        endBusy(saveButton);
        handleActionError(err);
      }
    });
    actions.appendChild(saveButton);
    actions.appendChild(makeButton("Cancel", "btn", function () {
      clearNode(panel);
      panel.hidden = true;
    }));
    panel.appendChild(actions);
  }

  async function refreshBucketsFromServer() {
    const results = await Promise.all([
      api("/api/v1/buckets"),
      fetchAll("/api/v1/groups", "groups")
    ]);
    const data = results[0];
    if (!data || !Array.isArray(data.buckets)) {
      throw new Error("Unexpected response from server.");
    }
    state.bucketGroups = results[1];
    state.buckets = data.buckets;
    populateBucketParentSelect();
    renderBuckets();
    return data.buckets;
  }

  async function loadBuckets() {
    await runListLoad("buckets", "buckets-list", 4, null, async function (isCurrent) {
      const results = await Promise.all([
        api("/api/v1/buckets"),
        fetchAll("/api/v1/users", "users"),
        fetchAll("/api/v1/groups", "groups")
      ]);
      if (!isCurrent()) {
        return true;
      }
      const bucketData = results[0];
      const users = results[1];
      const groups = results[2];
      if (!bucketData || !Array.isArray(bucketData.buckets)) {
        throw new Error("Unexpected response from server.");
      }
      if (!isCurrent()) {
        return true;
      }
      state.bucketUsers = users;
      state.bucketGroups = groups;
      state.buckets = bucketData.buckets;
      populateBucketParentSelect();
      renderBuckets();
      finishList("buckets-list");
      return true;
    });
  }

  async function onBucketSubmit(event) {
    event.preventDefault();
    clearNotification();
    clearFormError("bucket-error");
    const button = byId("bucket-submit");
    if (button.dataset.busy === "1") {
      return;
    }
    const name = byId("bucket-name").value.trim();
    const parentId = byId("bucket-parent").value;
    if (!name) {
      showFormError("bucket-error", "Enter a bucket name.");
      return;
    }
    if (!beginBusy(button, "Creating bucket")) {
      return;
    }
    try {
      const body = { name: name };
      if (parentId) {
        body.parent_id = parentId;
      }
      const created = await api("/api/v1/buckets", { method: "POST", body: body });
      const buckets = await refreshBucketsFromServer();
      let verified = false;
      buckets.forEach(function (entry) {
        if (String(entry.id) === String(created.id) && entry.name === name) {
          verified = true;
        }
      });
      if (!verified) {
        throw new Error("Created bucket was not returned by read-back.");
      }
      notify("Bucket created and verified by read-back.", "success");
      byId("bucket-form").reset();
      setDisclosure("bucket-toggle", "bucket-form-body", false, false);
    } catch (err) {
      showFormError("bucket-error", err && err.message ? err.message : "Could not create bucket.");
      handleActionError(err);
    } finally {
      endBusy(button);
    }
  }

  async function deleteBucket(bucket, button) {
    try {
      await api("/api/v1/buckets/" + encodeURIComponent(bucket.id), { method: "DELETE" });
      await refreshBucketsFromServer();
      notify("Bucket deleted.", "success");
    } catch (err) {
      if (button) {
        endBusy(button);
      }
      handleActionError(err);
    }
  }

  function loadSettingsTab(tab) {
    if (tab === "sites") {
      loadSites();
      if (state.selectedSiteId) {
        loadDevices(state.selectedSiteId);
      } else {
        showListMessage("devices-list", "Select a site to view its devices.");
        clearNode(byId("devices-pager"));
      }
    } else if (tab === "dashboards") {
      loadDashboards();
      loadDashboardOptions();
    } else if (tab === "buckets") {
      loadBuckets();
    } else if (tab === "users") {
      loadUsersAndGroups();
    } else if (tab === "cameras") {
      if (cameraUi() && typeof cameraUi().loadSettings === "function") {
        cameraUi().loadSettings();
      }
    } else if (tab === "tokens") {
      loadTokens();
    } else if (tab === "account") {
      renderUserIdentity();
    }
  }

  function switchSettingsTab(tab) {
    tab = sanitizeSettingsTab(tab);
    clearTokenReveal();
    clearAllFormErrors();
    clearNotification();
    state.settingsTab = tab;
    const activeTabButton = updateSettingsTabs();
    scrollTabIntoView(activeTabButton);
    scheduleTabPill();
    loadSettingsTab(tab);
  }

  function updatePrimaryNav() {
    document.querySelectorAll(".side-nav-item").forEach(function (button) {
      const active = button.getAttribute("data-page") === state.activePage;
      button.classList.toggle("is-active", active);
      if (active) {
        button.setAttribute("aria-current", "page");
      } else {
        button.removeAttribute("aria-current");
      }
    });
    PRIMARY_PAGES.forEach(function (name) {
      const page = byId("page-" + name);
      if (page) {
        page.hidden = name !== state.activePage;
      }
    });
  }

  function switchPage(page) {
    if (PRIMARY_PAGES.indexOf(page) === -1) {
      page = "dashboards";
    }
    if (page === "cameras") {
      const cameras = cameraUi();
      if (!cameras || typeof cameras.isPermitted !== "function" || !cameras.isPermitted()) {
        page = "dashboards";
      }
    }
    state.activePage = page;
    closeDashboardViewer();
    if (isMobileLayout() && state.drawerOpen) {
      closeDrawer(true);
    }
    if (page === "dashboards") {
      clearTokenReveal();
      clearAllFormErrors();
      clearNotification();
    }
    updatePrimaryNav();
    if (page === "dashboards") {
      loadDashboardTree();
    } else if (page === "settings") {
      switchSettingsTab(sanitizeSettingsTab(state.settingsTab));
    }
    if (cameraUi() && typeof cameraUi().onPageChange === "function") {
      cameraUi().onPageChange(page);
    }
    scheduleTabPill();
  }

  function applySidebarState() {
    const shell = byId("app-shell");
    const sidebar = byId("sidebar");
    const toggle = byId("sidebar-toggle");
    const menu = byId("menu-toggle");
    const dashboardMenu = byId("dashboard-menu-btn");
    const backdrop = byId("sidebar-backdrop");
    if (!shell) {
      return;
    }
    const mobile = isMobileLayout();
    if (mobile) {
      shell.classList.remove("is-collapsed");
      shell.classList.toggle("is-drawer-open", state.drawerOpen);
      if (sidebar) {
        if (state.drawerOpen) {
          sidebar.removeAttribute("inert");
          sidebar.removeAttribute("aria-hidden");
        } else {
          sidebar.setAttribute("inert", "");
          sidebar.setAttribute("aria-hidden", "true");
        }
      }
      if (backdrop) {
        backdrop.hidden = !state.drawerOpen;
      }
      if (menu) {
        menu.setAttribute("aria-expanded", state.drawerOpen ? "true" : "false");
        menu.setAttribute("aria-label", state.drawerOpen ? "Close navigation" : "Open navigation");
        menu.setAttribute("title", state.drawerOpen ? "Close navigation" : "Open navigation");
      }
      if (dashboardMenu) {
        dashboardMenu.setAttribute("aria-expanded", state.drawerOpen ? "true" : "false");
        dashboardMenu.setAttribute("aria-label", state.drawerOpen ? "Close navigation" : "Open navigation");
        dashboardMenu.setAttribute("title", state.drawerOpen ? "Close navigation" : "Open navigation");
      }
    } else {
      state.drawerOpen = false;
      shell.classList.remove("is-drawer-open");
      shell.classList.toggle("is-collapsed", state.sidebarCollapsed);
      if (sidebar) {
        sidebar.removeAttribute("inert");
        sidebar.removeAttribute("aria-hidden");
      }
      if (backdrop) {
        backdrop.hidden = true;
      }
      if (menu) {
        menu.setAttribute("aria-expanded", "false");
      }
      if (dashboardMenu) {
        dashboardMenu.setAttribute("aria-expanded", "false");
      }
      if (toggle) {
        toggle.setAttribute("aria-expanded", state.sidebarCollapsed ? "false" : "true");
        const label = state.sidebarCollapsed ? "Expand sidebar" : "Collapse sidebar";
        toggle.setAttribute("aria-label", label);
        toggle.setAttribute("title", label);
      }
    }
    scheduleTabPill();
  }

  function getDrawerFocusables() {
    const sidebar = byId("sidebar");
    if (!sidebar) {
      return [];
    }
    return Array.prototype.slice.call(
      sidebar.querySelectorAll("button:not([disabled]):not([hidden]), [href], input:not([disabled]):not([hidden]), select:not([disabled]):not([hidden])")
    ).filter(function (node) {
      return node.offsetParent !== null;
    });
  }

  function openDrawer() {
    if (!isMobileLayout()) {
      return;
    }
    state.drawerOpen = true;
    applySidebarState();
    const closeButton = byId("sidebar-close");
    const target = closeButton || getDrawerFocusables()[0];
    if (target && typeof target.focus === "function") {
      try {
        target.focus({ preventScroll: true });
      } catch (err) {
        target.focus();
      }
    }
  }

  function closeDrawer(restoreFocus) {
    if (!state.drawerOpen) {
      return;
    }
    state.drawerOpen = false;
    applySidebarState();
    if (restoreFocus) {
      const menu = document.body.classList.contains("is-dashboard-view")
        ? byId("dashboard-menu-btn")
        : byId("menu-toggle");
      if (menu && typeof menu.focus === "function") {
        try {
          menu.focus({ preventScroll: true });
        } catch {
          menu.focus();
        }
      }
    }
  }

  function toggleDrawer() {
    if (state.drawerOpen) {
      closeDrawer(true);
    } else {
      openDrawer();
    }
  }

  function handleDrawerKeydown(event) {
    if (!state.drawerOpen || !isMobileLayout()) {
      return;
    }
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      closeDrawer(true);
      return;
    }
    if (event.key !== "Tab") {
      return;
    }
    const items = getDrawerFocusables();
    if (!items.length) {
      return;
    }
    const current = items.indexOf(document.activeElement);
    if (event.shiftKey) {
      if (current <= 0) {
        event.preventDefault();
        items[items.length - 1].focus();
      }
    } else if (current === -1 || current === items.length - 1) {
      event.preventDefault();
      items[0].focus();
    }
  }

  const FIELD_ERROR_MESSAGES = {
    "dashboard-slug": "Slug must contain only lowercase letters, digits and hyphens (1-80 characters).",
    "site-url": "Enter a valid Home Assistant URL, including http:// or https://.",
    "site-token-env": "Enter an environment variable name: letters, digits and underscores, starting with a letter or underscore.",
    "user-username": "Username must be 3-32 characters: lowercase letters, digits, underscore, hyphen or dot; starts with a letter or digit.",
    "setup-username": "Username must be 3-32 characters: lowercase letters, digits, underscore, hyphen or dot; starts with a letter or digit.",
    "setup-password": "Password must be 10-256 characters.",
    "setup-confirm": "Confirm password must be 10-256 characters.",
    "user-password": "Password must be 10-256 characters.",
    "password-new": "New password must be 10-256 characters.",
    "password-confirm": "Confirm password must be 10-256 characters."
  };

  function friendlyValidationMessage(field) {
    const validity = field && field.validity ? field.validity : null;
    if (!validity) {
      return "Check the highlighted field.";
    }
    let name = "This field";
    if (field.id) {
      const labelNode = document.querySelector("label[for=\"" + field.id + "\"]");
      if (labelNode) {
        name = labelNode.textContent.replace(/\s+/g, " ").trim() || name;
      }
    }
    const custom = FIELD_ERROR_MESSAGES[field.id];
    if (validity.valueMissing) {
      return name + " is required.";
    }
    if (validity.typeMismatch) {
      return custom || (name + " has an invalid format.");
    }
    if (validity.patternMismatch) {
      return custom || (name + " has an invalid format.");
    }
    if (validity.tooShort) {
      const min = field.getAttribute("minlength");
      return custom || (name + " must be at least " + (min || "the minimum") + " characters.");
    }
    if (validity.tooLong) {
      const max = field.getAttribute("maxlength");
      return name + " must be no more than " + (max || "the maximum") + " characters.";
    }
    return custom || (name + " is invalid.");
  }

  function bindFormValidation(formId, errorId) {
    const form = byId(formId);
    if (!form) {
      return;
    }
    form.addEventListener("invalid", function (event) {
      const field = event.target;
      if (!field || !field.validity) {
        return;
      }
      showFormError(errorId, friendlyValidationMessage(field));
    }, true);
    form.addEventListener("input", function () {
      clearFormError(errorId);
    });
  }

  function init() {
    byId("login-form").addEventListener("submit", onLogin);
    byId("setup-form").addEventListener("submit", onSetupSubmit);
    bindFormValidation("login-form", "login-error");
    bindFormValidation("setup-form", "setup-error");
    bindFormValidation("dashboard-form", "dashboard-error");
    bindFormValidation("site-form", "site-error");
    bindFormValidation("bucket-form", "bucket-error");
    bindFormValidation("user-form", "user-error");
    bindFormValidation("group-form", "group-error");
    bindFormValidation("add-member-form", "add-member-error");
    bindFormValidation("token-form", "token-error");
    bindFormValidation("password-form", "password-error");
    byId("logout-btn").addEventListener("click", onLogout);
    document.querySelectorAll(".side-nav-item").forEach(function (button) {
      button.addEventListener("click", function () {
        const page = button.getAttribute("data-page");
        if (page === "dashboards" && state.sidebarCollapsed && !isMobileLayout()) {
          state.sidebarCollapsed = false;
          applySidebarState();
        }
        switchPage(page);
      });
    });
    document.querySelectorAll(".nav-tab").forEach(function (button) {
      button.addEventListener("click", function () {
        switchSettingsTab(button.getAttribute("data-settings-tab"));
      });
    });
    const tabsNav = document.querySelector(".settings-tabs");
    if (tabsNav) {
      tabsNav.addEventListener("keydown", function (event) {
        if (event.key !== "ArrowRight" && event.key !== "ArrowLeft" && event.key !== "ArrowUp" && event.key !== "ArrowDown" && event.key !== "Home" && event.key !== "End") {
          return;
        }
        if (event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) {
          return;
        }
        const tabs = getVisibleTabs();
        if (!tabs.length) {
          return;
        }
        const currentIndex = tabs.indexOf(document.activeElement);
        let nextIndex = currentIndex === -1 ? 0 : currentIndex;
        if (event.key === "ArrowRight" || event.key === "ArrowDown") {
          nextIndex = (nextIndex + 1) % tabs.length;
        } else if (event.key === "ArrowLeft" || event.key === "ArrowUp") {
          nextIndex = (nextIndex - 1 + tabs.length) % tabs.length;
        } else if (event.key === "Home") {
          nextIndex = 0;
        } else if (event.key === "End") {
          nextIndex = tabs.length - 1;
        }
        event.preventDefault();
        const target = tabs[nextIndex];
        switchSettingsTab(target.getAttribute("data-settings-tab"));
        target.focus();
      });
    }
    const sidebarToggle = byId("sidebar-toggle");
    if (sidebarToggle) {
      sidebarToggle.addEventListener("click", function () {
        state.sidebarCollapsed = !state.sidebarCollapsed;
        applySidebarState();
      });
    }
    const menuToggle = byId("menu-toggle");
    if (menuToggle) {
      menuToggle.addEventListener("click", toggleDrawer);
    }
    const dashboardMenuToggle = byId("dashboard-menu-btn");
    if (dashboardMenuToggle) {
      dashboardMenuToggle.addEventListener("click", toggleDrawer);
    }
    const sidebarClose = byId("sidebar-close");
    if (sidebarClose) {
      sidebarClose.addEventListener("click", function () {
        closeDrawer(true);
      });
    }
    const sidebarBackdrop = byId("sidebar-backdrop");
    if (sidebarBackdrop) {
      sidebarBackdrop.addEventListener("click", function () {
        closeDrawer(true);
      });
    }
    document.addEventListener("keydown", handleDrawerKeydown);
    if (typeof window.matchMedia === "function") {
      const mobileMq = window.matchMedia(MOBILE_QUERY);
      const handleLayoutChange = function () {
        if (!isMobileLayout()) {
          state.drawerOpen = false;
        }
        applySidebarState();
      };
      if (typeof mobileMq.addEventListener === "function") {
        mobileMq.addEventListener("change", handleLayoutChange);
      } else if (typeof mobileMq.addListener === "function") {
        mobileMq.addListener(handleLayoutChange);
      }
    }
    window.addEventListener("resize", scheduleTabPill);
    bindDisclosure("dashboard-toggle", "dashboard-form-body", {
      errorId: "dashboard-error",
      canClose: function () {
        const submit = byId("dashboard-submit");
        return !(submit && submit.dataset.busy === "1");
      },
      onClose: function () {
        const wasEditing = !!(byId("dashboard-id") && byId("dashboard-id").value);
        resetDashboardForm();
        loadDashboardOptions();
        if (wasEditing) {
          announce("Dashboard edit cancelled.");
        }
      }
    });
    bindDisclosure("site-toggle", "site-form-body", { errorId: "site-error" });
    bindDisclosure("bucket-toggle", "bucket-form-body", { errorId: "bucket-error" });
    bindDisclosure("user-toggle", "user-form-body", { errorId: "user-error" });
    bindDisclosure("group-toggle", "group-form-body", { errorId: "group-error" });
    bindDisclosure("token-toggle", "token-form-body", { errorId: "token-error" });
    byId("dashboard-form").addEventListener("submit", onDashboardSubmit);
    const dashboardPublic = byId("dashboard-public");
    if (dashboardPublic) {
      dashboardPublic.addEventListener("change", syncDashboardSharingControls);
    }
    byId("dashboard-cancel").addEventListener("click", function () {
      resetDashboardForm();
      loadDashboardOptions();
      clearNotification();
    });
    const reloadButton = byId("dashboard-reload");
    reloadButton.addEventListener("click", async function () {
      const id = byId("dashboard-id").value;
      if (!id || !beginBusy(reloadButton, "Reloading")) {
        return;
      }
      try {
        await runAction(function () {
          return openDashboardEdit(id);
        });
      } finally {
        endBusy(reloadButton);
      }
    });
    byId("site-form").addEventListener("submit", onSiteSubmit);
    const deviceSearch = byId("device-search");
    if (deviceSearch) {
      deviceSearch.addEventListener("input", function () {
        state.deviceFilters.q = deviceSearch.value;
        updateDeviceFilterVisibility();
        clearDeviceFilterDebounce();
        state.deviceFilterDebounce = setTimeout(function () {
          state.deviceFilterDebounce = null;
          reloadDevicesWithFilters();
        }, 250);
      });
    }
    ["device-area-filter", "device-floor-filter", "device-bucket-filter"].forEach(function (id) {
      const control = byId(id);
      if (!control) {
        return;
      }
      control.addEventListener("change", function () {
        const areaSelect = byId("device-area-filter");
        const floorSelect = byId("device-floor-filter");
        const bucketSelect = byId("device-bucket-filter");
        state.deviceFilters.area_id = areaSelect ? areaSelect.value : "";
        state.deviceFilters.floor_id = floorSelect ? floorSelect.value : "";
        state.deviceFilters.bucket_id = isAdmin() && bucketSelect ? bucketSelect.value : "";
        clearDeviceFilterDebounce();
        reloadDevicesWithFilters();
      });
    });
    const clearDeviceFilters = byId("device-clear-filters");
    if (clearDeviceFilters) {
      clearDeviceFilters.addEventListener("click", function () {
        resetDeviceFilters();
        reloadDevicesWithFilters();
      });
    }
    byId("bucket-form").addEventListener("submit", onBucketSubmit);
    byId("user-form").addEventListener("submit", onUserSubmit);
    byId("group-form").addEventListener("submit", onGroupSubmit);
    byId("add-member-form").addEventListener("submit", onAddMemberSubmit);
    const groupDelete = byId("group-delete-btn");
    if (groupDelete) {
      attachHoldBehavior(groupDelete, "Hold to delete group", deleteSelectedGroup, {
        ariaLabel: "Hold to delete selected group",
        holdingLabel: "Keep holding\u2026",
        busyLabel: "Deleting"
      });
    }
    byId("token-form").addEventListener("submit", onTokenSubmit);
    byId("copy-token-btn").addEventListener("click", onCopyToken);
    byId("dismiss-token-btn").addEventListener("click", clearTokenReveal);
    byId("password-form").addEventListener("submit", onPasswordSubmit);
    window.addEventListener("message", onDashboardHello);
    document.addEventListener("visibilitychange", function () {
      if (!document.hidden && state.selectedDashboardId) {
        refreshDashboardLive();
      }
    });
    window.addEventListener("pagehide", function () {
      stopDashboardLive();
      clearTokenReveal();
      clearAllNotifications();
    });
    if (cameraUi() && typeof cameraUi().init === "function") {
      cameraUi().init({
        api: api,
        fetchAll: fetchAll,
        notify: notify,
        handleError: handleActionError,
        revalidateSession: revalidateUiSession,
        getUiState: getCameraUiState,
        onNoCameras: function () {
          if (state.activePage === "cameras") {
            switchPage("dashboards");
          }
        }
      });
    }
    checkSession();
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init);
  } else {
    init();
  }
})();
