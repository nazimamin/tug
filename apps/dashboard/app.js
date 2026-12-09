"use strict";

(function () {
  const KEY_STORAGE = "tug.apiKey";
  const THEME_STORAGE = "tug.theme";
  const THEMES = ["system", "light", "dark"];
  const STARVED_MIN = 5;
  const STARVED_LIST_MAX = 3;
  const NOTICE_TTL_MS = 60000;

  const state = {
    server: null,
    accounts: [],
    sessions: [],
    clients: null,
    routes: [],
    settings: null,
    accountUsage: new Map(),
    usageWindow: "total",
    sortCol: "lastSeen",
    sortDir: "desc",
    filterProject: "",
    filterClient: "",
    cardNotices: new Map(),
    sseAbort: null,
    sseReconnectTimer: null,
    refreshTimer: null,
    globalNoticeTimer: null,
    busy: false,
  };

  function el(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  function clear(node) {
    while (node.firstChild) node.removeChild(node.firstChild);
  }

  function getApiKey() {
    try {
      return window.localStorage.getItem(KEY_STORAGE) || "";
    } catch (_) {
      return "";
    }
  }

  function setApiKey(value) {
    try {
      if (value) window.localStorage.setItem(KEY_STORAGE, value);
      else window.localStorage.removeItem(KEY_STORAGE);
    } catch (_) {
      // Storage unavailable.
    }
  }

  function getTheme() {
    try {
      const saved = window.localStorage.getItem(THEME_STORAGE);
      return THEMES.includes(saved) ? saved : "system";
    } catch (_) {
      return "system";
    }
  }

  function applyTheme(theme) {
    document.documentElement.setAttribute("data-theme", theme);
    const btn = document.getElementById("btn-theme");
    if (btn) btn.textContent = "Theme: " + theme;
    try {
      window.localStorage.setItem(THEME_STORAGE, theme);
    } catch (_) {
      // Storage unavailable.
    }
  }

  function authHeaders(extra) {
    const headers = Object.assign({}, extra || {});
    const key = getApiKey();
    if (key) headers.Authorization = "Bearer " + key;
    return headers;
  }

  async function apiFetch(path, options) {
    const opts = Object.assign({ method: "GET" }, options || {});
    opts.headers = authHeaders(opts.headers);
    const res = await fetch(path, opts);
    if (res.status === 401) {
      openKeyModal("Authentication required. Enter a valid Tug API key.");
      throw new Error("Unauthorized (401)");
    }
    const text = await res.text();
    let body = null;
    if (text) {
      try {
        body = JSON.parse(text);
      } catch (_) {
        body = null;
      }
    }
    if (!res.ok) {
      const msg = (body && (body.detail || body.title)) || ("HTTP " + res.status);
      const err = new Error(msg);
      err.status = res.status;
      err.problem = body;
      throw err;
    }
    return body;
  }

  function setGlobalNotice(message, level) {
    const box = document.getElementById("global-notice");
    if (!box) return;
    if (state.globalNoticeTimer) {
      clearTimeout(state.globalNoticeTimer);
      state.globalNoticeTimer = null;
    }
    if (!message) {
      box.className = "notice hidden";
      box.textContent = "";
      return;
    }
    box.className = "notice notice-" + (level || "info");
    box.textContent = message;
    state.globalNoticeTimer = setTimeout(function () {
      box.className = "notice hidden";
      box.textContent = "";
    }, 10000);
  }

  function setCardNotice(accountId, message, level) {
    const expiresAt = Date.now() + NOTICE_TTL_MS;
    state.cardNotices.set(accountId, { message: message, level: level || "info", expiresAt: expiresAt });
    renderAccounts();
  }

  function pruneExpiredNotices() {
    const now = Date.now();
    let removed = false;
    for (const [id, entry] of state.cardNotices.entries()) {
      if (entry.expiresAt <= now) {
        state.cardNotices.delete(id);
        removed = true;
      }
    }
    if (removed) renderAccounts();
  }

  function isActionRefused(action) {
    const caller = state.server && state.server.caller;
    if (!caller) return false;
    if (caller.kind === "operator") return false;
    if (Array.isArray(caller.refused) && caller.refused.includes(action)) return true;
    if (caller.scope === "read" || caller.scope === "inference") return true;
    return false;
  }

  function formatInt(n) {
    if (typeof n !== "number" || !Number.isFinite(n)) return "0";
    return n.toLocaleString();
  }

  function formatCompact(n) {
    if (typeof n !== "number" || !Number.isFinite(n)) return "0";
    if (n >= 1000000) return (n / 1000000).toFixed(1) + "M";
    if (n >= 1000) return (n / 1000).toFixed(1) + "k";
    return String(n);
  }

  function formatUsd(n) {
    if (typeof n !== "number" || !Number.isFinite(n)) return "$0.00";
    return "$" + n.toFixed(2);
  }

  function formatRelative(iso) {
    if (!iso) return "—";
    const ms = Date.parse(iso);
    if (!Number.isFinite(ms)) return iso;
    const diffSec = Math.round((ms - Date.now()) / 1000);
    const abs = Math.abs(diffSec);
    let text;
    if (abs < 60) text = abs + "s";
    else if (abs < 3600) text = Math.floor(abs / 60) + "m";
    else if (abs < 86400) text = Math.floor(abs / 3600) + "h " + Math.floor((abs % 3600) / 60) + "m";
    else text = Math.floor(abs / 86400) + "d " + Math.floor((abs % 86400) / 3600) + "h";
    return diffSec >= 0 ? "in " + text : text + " ago";
  }

  function providerLabel(p) {
    if (p === "anthropic") return "Claude";
    if (p === "codex") return "Codex";
    return String(p || "Unknown");
  }

  function projectName(folder) {
    if (!folder) return "—";
    const clean = String(folder).replace(/\/+$/, "");
    const idx = clean.lastIndexOf("/");
    return idx >= 0 ? clean.slice(idx + 1) : clean;
  }

  function openKeyModal(message) {
    const modal = document.getElementById("key-modal");
    const msg = document.getElementById("key-modal-msg");
    const input = document.getElementById("key-input");
    if (msg && message) msg.textContent = message;
    if (input) input.value = getApiKey();
    if (modal) modal.classList.remove("hidden");
    if (input) input.focus();
  }

  function closeKeyModal() {
    const modal = document.getElementById("key-modal");
    if (modal) modal.classList.add("hidden");
  }

  async function refreshAll() {
    if (state.busy) return;
    state.busy = true;
    try {
      const results = await Promise.all([
        apiFetch("/v1/server"),
        apiFetch("/v1/accounts"),
        apiFetch("/v1/sessions"),
        apiFetch("/v1/clients"),
        apiFetch("/v1/routes/preview"),
        apiFetch("/v1/settings"),
        apiFetch("/v1/usage?by=account&window=7d").catch(function () {
          return null;
        }),
      ]);
      state.server = results[0];
      state.accounts = (results[1] && results[1].accounts) || [];
      state.sessions = (results[2] && results[2].sessions) || [];
      state.clients = results[3];
      state.routes = (results[4] && results[4].routes) || [];
      state.settings = results[5];
      state.accountUsage = new Map();
      const usageSummary = results[6];
      if (usageSummary && Array.isArray(usageSummary.rows)) {
        usageSummary.rows.forEach(function (row) {
          const id = Number(row.key);
          if (Number.isFinite(id) && row.totals) {
            state.accountUsage.set(id, row.totals);
          }
        });
      }
      renderAll();
    } catch (err) {
      if (err && err.status !== 401) {
        setGlobalNotice("Refresh failed: " + err.message, "danger");
      }
    } finally {
      state.busy = false;
    }
  }

  function scheduleRefresh() {
    if (state.refreshTimer) return;
    state.refreshTimer = setTimeout(function () {
      state.refreshTimer = null;
      refreshAll();
    }, 250);
  }

  function setSseStatus(label, variant) {
    const pill = document.getElementById("sse-pill");
    if (!pill) return;
    pill.textContent = "SSE: " + label;
    pill.className = "pill pill-" + variant;
  }

  async function connectSse() {
    if (state.sseAbort) {
      state.sseAbort.abort();
      state.sseAbort = null;
    }
    if (state.sseReconnectTimer) {
      clearTimeout(state.sseReconnectTimer);
      state.sseReconnectTimer = null;
    }
    const controller = new AbortController();
    state.sseAbort = controller;
    setSseStatus("connecting", "muted");

    try {
      const res = await fetch("/v1/events", {
        method: "GET",
        headers: authHeaders({ Accept: "text/event-stream" }),
        signal: controller.signal,
      });
      if (res.status === 401) {
        setSseStatus("unauthorized", "danger");
        openKeyModal("Authentication required for live event stream.");
        return;
      }
      if (!res.ok || !res.body) {
        throw new Error("HTTP " + res.status);
      }
      setSseStatus("live", "ok");
      const reader = res.body.getReader();
      const decoder = new TextDecoder();
      let buffer = "";
      let eventName = "";
      while (true) {
        const chunk = await reader.read();
        if (chunk.done) break;
        buffer += decoder.decode(chunk.value, { stream: true });
        let nl;
        while ((nl = buffer.indexOf("\n")) >= 0) {
          const line = buffer.slice(0, nl).replace(/\r$/, "");
          buffer = buffer.slice(nl + 1);
          if (line.startsWith("event:")) {
            eventName = line.slice(6).trim();
          } else if (line === "") {
            if (eventName && eventName !== "hello") {
              scheduleRefresh();
            }
            eventName = "";
          }
        }
      }
      throw new Error("stream ended");
    } catch (err) {
      if (controller.signal.aborted) return;
      setSseStatus("reconnecting", "warn");
      state.sseReconnectTimer = setTimeout(connectSse, 3000);
    }
  }

  function renderTopbar() {
    const meta = document.getElementById("server-meta");
    const callerPill = document.getElementById("caller-pill");
    const reloadBtn = document.getElementById("btn-reload");
    const probeBtn = document.getElementById("btn-probe");
    const thresholdForm = document.getElementById("threshold-form");
    const thresholdInput = document.getElementById("threshold-input");

    if (state.server && meta) {
      const parts = [
        "v" + state.server.version,
        "proxy " + state.server.proxy.address,
        state.server.counts.requests_in_flight + " in flight",
      ];
      meta.textContent = parts.join(" · ");
    }

    if (callerPill) {
      const caller = state.server && state.server.caller;
      if (caller && caller.kind === "client") {
        callerPill.textContent = "client: " + (caller.client || "key") + " (" + (caller.scope || "read") + ")";
        callerPill.className = "pill pill-info";
      } else {
        callerPill.className = "pill pill-muted hidden";
      }
    }

    if (reloadBtn) reloadBtn.classList.toggle("hidden", isActionRefused("reload"));
    if (probeBtn) probeBtn.classList.toggle("hidden", isActionRefused("probe"));
    if (thresholdForm) thresholdForm.classList.toggle("hidden", isActionRefused("threshold"));

    if (thresholdInput && state.server && state.server.thresholds && typeof state.server.thresholds.default === "number") {
      if (document.activeElement !== thresholdInput) {
        thresholdInput.value = String(Math.round(state.server.thresholds.default * 100));
      }
    }
  }

  function renderBanners() {
    const wrap = document.getElementById("banners");
    if (!wrap) return;
    clear(wrap);

    if (state.server && state.server.drain && state.server.drain.draining) {
      const b = el("div", "banner banner-warn");
      b.appendChild(el("div", "banner-title", "Proxy is draining"));
      b.appendChild(
        el(
          "div",
          null,
          "New inference requests receive 503 while " +
            formatInt(state.server.drain.in_flight) +
            " in-flight request(s) finish" +
            (state.server.drain.since ? " (since " + formatRelative(state.server.drain.since) + ")" : "") +
            "."
        )
      );
      wrap.appendChild(b);
    }

    // Starved conversations banner: active sessions with starved >= STARVED_MIN, worst first, top 3 + overflow.
    const starved = state.sessions
      .filter(function (s) {
        return s.active && (s.starved || 0) >= STARVED_MIN;
      })
      .sort(function (a, b) {
        return (b.starved || 0) - (a.starved || 0);
      });

    if (starved.length > 0) {
      const b = el("div", "banner banner-danger");
      b.appendChild(
        el(
          "div",
          "banner-title",
          "Starved conversations (" + starved.length + " active with " + STARVED_MIN + "+ consecutive failures)"
        )
      );
      const list = el("ul", "banner-list");
      starved.slice(0, STARVED_LIST_MAX).forEach(function (s) {
        const label = (s.title || s.id.slice(0, 8)) + " (" + projectName(s.folder) + ") — " + s.starved + " failed attempts";
        list.appendChild(el("li", null, label));
      });
      if (starved.length > STARVED_LIST_MAX) {
        list.appendChild(el("li", null, "+" + (starved.length - STARVED_LIST_MAX) + " more starved conversation(s)"));
      }
      b.appendChild(list);

      const allBlocked =
        state.accounts.length > 0 &&
        state.accounts.every(function (a) {
          return a.disabled || a.cannot_serve !== null;
        });
      if (allBlocked) {
        b.appendChild(
          el("div", "meta", "Fleet stalled: every account is currently disabled, throttled, over threshold, or in error.")
        );
      }
      wrap.appendChild(b);
    }

    // Account attention banner: only error and disabled accounts (omit normal quota/throttle/cordon states).
    const attention = state.accounts.filter(function (a) {
      return a.disabled || (a.state && a.state.kind === "error");
    });

    if (attention.length > 0) {
      const b = el("div", "banner banner-warn");
      b.appendChild(el("div", "banner-title", "Accounts needing attention (" + attention.length + ")"));
      const list = el("ul", "banner-list");
      attention.forEach(function (a) {
        let reason;
        if (a.state && a.state.kind === "error") {
          const isRelogin = a.state.code === "refresh_rejected" || a.state.code === "credential_rejected";
          reason = isRelogin
            ? "error (re-login required): " + (a.state.detail || a.state.code)
            : "error (upstream refusal): " + (a.state.detail || a.state.code);
        } else {
          reason = "disabled";
        }
        list.appendChild(el("li", null, a.name + " [" + providerLabel(a.provider) + "] — " + reason));
      });
      b.appendChild(list);
      wrap.appendChild(b);
    }
  }

  function appendQuotaBar(container, label, ratio, resetsAt, detailText) {
    const row = el("div", "quota-row");
    const top = el("div", "quota-label");
    top.appendChild(el("span", null, label));
    const pct = typeof ratio === "number" && Number.isFinite(ratio) ? Math.round(ratio * 100) : null;
    const rightText = detailText || (pct !== null ? pct + "%" + (resetsAt ? " · " + formatRelative(resetsAt) : "") : "—");
    top.appendChild(el("span", "meta", rightText));
    row.appendChild(top);

    const bar = document.createElement("progress");
    bar.max = 100;
    bar.value = pct !== null ? Math.max(0, Math.min(100, pct)) : 0;
    let barClass = "quota-bar";
    if (pct !== null && pct >= 95) barClass += " danger";
    else if (pct !== null && pct >= 80) barClass += " warn";
    bar.className = barClass;
    row.appendChild(bar);
    container.appendChild(row);
  }

  function eligibleInProvider(provider, excludeId) {
    return state.accounts.filter(function (a) {
      return a.provider === provider && a.id !== excludeId && !a.disabled && !a.cordoned_at && !(a.state && a.state.kind === "error");
    }).length;
  }

  function formatMinorMoney(minor, currency, exponent) {
    if (typeof minor !== "number" || !Number.isFinite(minor)) return "—";
    const exp = Math.min(6, Math.max(0, typeof exponent === "number" ? exponent : 2));
    const major = Math.abs(minor) / Math.pow(10, exp);
    const sign = minor < 0 ? "-" : "";
    const num = major.toLocaleString(undefined, {
      minimumFractionDigits: exp,
      maximumFractionDigits: exp,
    });
    if (!currency || currency === "USD") return sign + "$" + num;
    return sign + currency + " " + num;
  }

  function appendMetaRow(container, label, rightText) {
    const row = el("div", "quota-row");
    const top = el("div", "quota-label");
    top.appendChild(el("span", null, label));
    top.appendChild(el("span", "meta", rightText));
    row.appendChild(top);
    container.appendChild(row);
  }

  function appendApiRateRow(container, label, limit, remaining, resetsAt) {
    if (typeof limit !== "number" || limit <= 0) return;
    const rem = Math.max(0, typeof remaining === "number" ? remaining : limit);
    const ratio = Math.max(0, Math.min(1, 1 - rem / limit));
    let detail = Math.round(ratio * 100) + "% · " + formatCompact(rem) + "/" + formatCompact(limit) + " left";
    if (resetsAt) detail += " · " + formatRelative(resetsAt);
    appendQuotaBar(container, label, ratio, resetsAt, detail);
  }

  function appendCreditSection(container, credit) {
    const est = credit.source === "local" ? "~" : "";
    const cur = credit.currency || "USD";
    const exp = credit.exponent;
    const wsSuffix = credit.workspace_id ? " · ws " + credit.workspace_id : "";
    const renewSuffix = credit.cycle_end ? " · renews " + formatRelative(credit.cycle_end) : "";
    const prepaid = typeof credit.amount_minor === "number";
    let detail;
    if (prepaid && typeof credit.remaining_minor === "number") {
      detail =
        credit.exceeded_minor > 0
          ? est + formatMinorMoney(credit.exceeded_minor, cur, exp) + " over" + renewSuffix
          : est +
            formatMinorMoney(credit.remaining_minor, cur, exp) +
            " / " +
            formatMinorMoney(credit.amount_minor, cur, exp) +
            " left" +
            renewSuffix;
    } else if (!prepaid && typeof credit.spent_minor === "number") {
      detail = est + formatMinorMoney(credit.spent_minor, cur, exp) + " spent" + renewSuffix;
    } else {
      detail = credit.error ? "error: " + credit.error.message : "not read yet";
    }
    if (credit.incomplete) detail += " (incomplete)";
    if (prepaid) {
      appendQuotaBar(container, "Credit" + wsSuffix, credit.used_fraction, credit.cycle_end, detail);
    } else {
      appendMetaRow(container, "Spend" + wsSuffix, detail);
    }
  }

  function renderAccountCard(account) {
    const wrap = el("div", "card-wrap");
    const notice = state.cardNotices.get(account.id);
    if (notice && notice.expiresAt > Date.now()) {
      const n = el("div", "card-notice " + (notice.level || ""), notice.message);
      wrap.appendChild(n);
    }

    let cardClass = "card";
    if (account.current) cardClass += " card-current";
    if (account.disabled) cardClass += " card-disabled";
    const card = el("article", cardClass);

    const head = el("div", "card-head");
    const titleWrap = el("div");
    titleWrap.appendChild(el("div", "card-title", account.name));
    const subParts = ["#" + account.id, "priority " + account.priority];
    if (account.plan && account.plan.codex_plan_type) subParts.push(account.plan.codex_plan_type);
    else if (account.plan && account.plan.max) subParts.push("Max");
    else if (account.plan && account.plan.pro) subParts.push("Pro");
    if (account.is_local_upstream) subParts.push("Local");
    else if (account.upstream) subParts.push("Custom");
    else if (account.auth_kind === "api_key") subParts.push("API");
    const idObj = account.identity || null;
    if (idObj && (idObj.org_name || idObj.org_uuid)) {
      subParts.push(idObj.org_name || idObj.org_uuid);
    }
    if (idObj && idObj.workspace_id) {
      subParts.push("ws " + idObj.workspace_id);
    }
    titleWrap.appendChild(el("div", "meta", subParts.join(" · ")));
    head.appendChild(titleWrap);

    const badges = el("div", "badges");
    if (account.current) badges.appendChild(el("span", "pill pill-info", "current"));
    if (account.disabled) badges.appendChild(el("span", "pill pill-danger", "disabled"));
    if (account.cordoned_at) {
      badges.appendChild(el("span", "pill pill-warn", "cordoned (" + (account.cordon_remaining || 0) + ")"));
    }
    if (account.state && account.state.kind === "error") {
      badges.appendChild(el("span", "pill pill-danger", "error"));
    } else if (account.state && account.state.kind === "resting") {
      badges.appendChild(el("span", "pill pill-warn", "resting " + formatRelative(account.state.until)));
    } else if (!account.disabled && !account.cordoned_at) {
      badges.appendChild(el("span", "pill pill-ok", "ok"));
    }
    head.appendChild(badges);
    card.appendChild(head);

    const quotas = el("div", "quota-list");
    const q = account.quota || {};
    if (q.five_hour && q.five_hour.used !== null && q.five_hour.used !== undefined) {
      appendQuotaBar(quotas, "5-hour", q.five_hour.used, q.five_hour.resets_at);
    }
    if (q.weekly && q.weekly.used !== null && q.weekly.used !== undefined) {
      appendQuotaBar(quotas, "Weekly", q.weekly.used, q.weekly.resets_at);
    }
    if (q.fable && q.fable.used !== null && q.fable.used !== undefined) {
      appendQuotaBar(quotas, "Fable 7d", q.fable.used, q.fable.resets_at);
    }
    if (q.sonnet && q.sonnet.used !== null && q.sonnet.used !== undefined) {
      appendQuotaBar(quotas, "Sonnet 7d", q.sonnet.used, q.sonnet.resets_at);
    }
    if (Array.isArray(q.codex_buckets)) {
      q.codex_buckets.forEach(function (b) {
        appendQuotaBar(quotas, b.name, b.used, b.resets_at);
      });
    }
    if (account.credit) {
      appendCreditSection(quotas, account.credit);
    }
    if (account.backend_quota) {
      const bq = account.backend_quota;
      if (typeof bq.utilization === "number" && Number.isFinite(bq.utilization)) {
        appendQuotaBar(quotas, bq.label || "Quota", bq.utilization, null, bq.text);
      } else {
        appendMetaRow(quotas, bq.label || "Quota", bq.text);
      }
    }
    if (q.api) {
      [
        ["Tokens/min", q.api.tokens_limit, q.api.tokens_remaining, q.api.resets_at],
        ["Input tok/min", q.api.input_tokens_limit, q.api.input_tokens_remaining, q.api.input_tokens_resets_at],
        ["Output tok/min", q.api.output_tokens_limit, q.api.output_tokens_remaining, q.api.output_tokens_resets_at],
        ["Requests/min", q.api.requests_limit, q.api.requests_remaining, q.api.requests_resets_at || q.api.resets_at],
      ].forEach(function (dim) {
        appendApiRateRow(quotas, dim[0], dim[1], dim[2], dim[3]);
      });
    }
    const usage7d = state.accountUsage.get(account.id);
    if (usage7d && usage7d.requests > 0) {
      const costText =
        usage7d.cost_micro > 0
          ? " · est. " + formatUsd(usage7d.cost_micro / 1000000)
          : usage7d.unpriced_requests > 0
            ? " · unpriced"
            : "";
      appendMetaRow(
        quotas,
        "Usage (7d)",
        formatInt(usage7d.requests) + " req · " + formatCompact(usage7d.tokens) + " tok" + costText
      );
    }
    if (!quotas.firstChild) {
      quotas.appendChild(el("div", "meta", "No quota reading observed yet."));
    }
    card.appendChild(quotas);

    const actions = el("div", "card-actions");

    if (!isActionRefused("switch")) {
      const btn = el("button", "btn", "Switch");
      btn.type = "button";
      btn.addEventListener("click", function () {
        runSwitch(account);
      });
      actions.appendChild(btn);
    }

    if (!isActionRefused("disable")) {
      const btn = el("button", "btn", account.disabled ? "Enable" : "Disable");
      btn.type = "button";
      btn.addEventListener("click", function () {
        runEnableDisable(account, account.disabled);
      });
      actions.appendChild(btn);
    }

    if (!isActionRefused("account-cordon")) {
      const isCordoned = Boolean(account.cordoned_at);
      const btn = el("button", "btn", isCordoned ? "Uncordon" : "Cordon");
      btn.type = "button";
      btn.addEventListener("click", function () {
        runCordon(account, !isCordoned);
      });
      actions.appendChild(btn);
    }

    if (!isActionRefused("priority")) {
      const btnFirst = el("button", "btn", "Prioritize");
      btnFirst.type = "button";
      btnFirst.addEventListener("click", function () {
        runPriority(account, "first");
      });
      actions.appendChild(btnFirst);

      // Deprioritize is hidden when account is disabled or cordoned.
      if (!account.disabled && !account.cordoned_at) {
        const btnLast = el("button", "btn", "Deprioritize");
        btnLast.type = "button";
        btnLast.addEventListener("click", function () {
          runPriority(account, "last");
        });
        actions.appendChild(btnLast);
      }
    }

    if (actions.firstChild) card.appendChild(actions);
    wrap.appendChild(card);
    return wrap;
  }

  function renderAccounts() {
    const groupsEl = document.getElementById("accounts-groups");
    const summaryEl = document.getElementById("accounts-summary");
    if (!groupsEl) return;
    clear(groupsEl);

    if (summaryEl) {
      summaryEl.textContent = state.accounts.length + " account(s)";
    }

    if (state.accounts.length === 0) {
      groupsEl.appendChild(el("div", "meta", "No accounts configured."));
      return;
    }

    const byProvider = new Map();
    state.accounts.forEach(function (a) {
      const key = a.provider || "other";
      if (!byProvider.has(key)) byProvider.set(key, []);
      byProvider.get(key).push(a);
    });

    for (const [provider, list] of byProvider.entries()) {
      const group = el("div", "provider-group");
      group.appendChild(el("h3", null, providerLabel(provider) + " (" + list.length + ")"));
      const grid = el("div", "cards-grid");
      list.forEach(function (a) {
        grid.appendChild(renderAccountCard(a));
      });
      group.appendChild(grid);
      groupsEl.appendChild(group);
    }
  }

  function renderRouting() {
    const body = document.getElementById("routing-body");
    const summary = document.getElementById("routing-summary");
    if (!body) return;
    clear(body);

    const rows = [];
    if (state.server && Array.isArray(state.server.next)) {
      state.server.next.forEach(function (n) {
        rows.push({
          name: "next:" + n.family,
          provider: providerLabel(n.provider),
          patterns: n.family,
          pinned: "—",
          target: n.account ? (n.account.name || "#" + n.account.id) : "none",
          status: n.account ? "ready" : "exhausted",
        });
      });
    }
    state.routes.forEach(function (r) {
      rows.push({
        name: r.name + (r.auto_created ? " (auto)" : ""),
        provider: providerLabel(r.provider),
        patterns: Array.isArray(r.patterns) ? r.patterns.join(", ") : "—",
        pinned: r.pinned ? (r.pinned.name || "#" + r.pinned.id) : "—",
        target: r.target ? (r.target.name || "#" + r.target.id) : "none",
        status: r.shadowed ? "shadowed" : (r.target ? "ready" : "unavailable"),
      });
    });

    if (summary) summary.textContent = rows.length + " route(s)";
    if (rows.length === 0) {
      const tr = el("tr");
      const td = el("td", "meta", "No active routes.");
      td.colSpan = 6;
      tr.appendChild(td);
      body.appendChild(tr);
      return;
    }

    rows.forEach(function (r) {
      const tr = el("tr");
      tr.appendChild(el("td", null, r.name));
      tr.appendChild(el("td", null, r.provider));
      tr.appendChild(el("td", null, r.patterns));
      tr.appendChild(el("td", null, r.pinned));
      tr.appendChild(el("td", null, r.target));
      tr.appendChild(el("td", null, r.status));
      body.appendChild(tr);
    });
  }

  function pickWindowCounters(row, win) {
    if (win === "total") return row.total || { requests: 0, connections: 0, input_tokens: 0, output_tokens: 0 };
    if (!row.windows || !row.windows[win]) {
      return { requests: 0, connections: 0, input_tokens: 0, output_tokens: 0 };
    }
    return row.windows[win];
  }

  function renderUsageTable(title, rows, showConnections) {
    const frag = document.createDocumentFragment();
    frag.appendChild(el("h3", "subhead", title));
    if (!rows || rows.length === 0) {
      frag.appendChild(el("div", "meta", "No activity recorded."));
      return frag;
    }
    const wrap = el("div", "table-wrap");
    const table = el("table", "data-table");
    const thead = el("thead");
    const hrow = el("tr");
    hrow.appendChild(el("th", null, "Name"));
    hrow.appendChild(el("th", "num", "Requests"));
    if (showConnections) hrow.appendChild(el("th", "num", "WS"));
    hrow.appendChild(el("th", "num", "Input"));
    hrow.appendChild(el("th", "num", "Output"));
    hrow.appendChild(el("th", null, "Last used (lifetime)"));
    thead.appendChild(hrow);
    table.appendChild(thead);

    const tbody = el("tbody");
    rows.forEach(function (r) {
      const c = pickWindowCounters(r, state.usageWindow);
      const tr = el("tr");
      tr.appendChild(el("td", null, r.name));
      tr.appendChild(el("td", "num", formatInt(c.requests)));
      if (showConnections) tr.appendChild(el("td", "num", formatInt(c.connections)));
      tr.appendChild(el("td", "num", formatCompact(c.input_tokens)));
      tr.appendChild(el("td", "num", formatCompact(c.output_tokens)));
      tr.appendChild(el("td", null, formatRelative(r.last_used)));
      tbody.appendChild(tr);
    });
    table.appendChild(tbody);
    wrap.appendChild(table);
    frag.appendChild(wrap);
    return frag;
  }

  function renderUsage() {
    const limitsWrap = document.getElementById("limits-wrap");
    const clientsWrap = document.getElementById("clients-wrap");
    const dimsWrap = document.getElementById("dimensions-wrap");
    if (!limitsWrap || !clientsWrap || !dimsWrap) return;
    clear(limitsWrap);
    clear(clientsWrap);
    clear(dimsWrap);

    const data = state.clients || { clients: [], dimensions: [], limits: [] };

    (data.limits || []).forEach(function (lim) {
      const card = el("div", "limit-card");
      card.appendChild(el("div", "card-title", lim.name + " weekly cap"));
      const ratio = lim.weekly_usd > 0 ? lim.spent_usd / lim.weekly_usd : 1;
      appendQuotaBar(
        card,
        formatUsd(lim.spent_usd) + " / " + formatUsd(lim.weekly_usd),
        ratio,
        lim.resets_at,
        formatUsd(lim.remaining_usd) + " left · resets " + formatRelative(lim.resets_at)
      );
      limitsWrap.appendChild(card);
    });

    clientsWrap.appendChild(renderUsageTable("Clients", data.clients || [], true));

    (data.dimensions || []).forEach(function (dim) {
      dimsWrap.appendChild(renderUsageTable("Dimension: " + dim.name, dim.rows || [], false));
    });
  }

  const SESSION_COLUMNS = [
    { key: "session", label: "Session", num: false },
    { key: "conv", label: "Conv", num: true },
    { key: "client", label: "Client", num: false },
    { key: "project", label: "Project", num: false },
    { key: "accounts", label: "Accounts", num: false },
    { key: "req", label: "Req", num: true },
    { key: "cacheRead", label: "Cache read", num: true },
    { key: "cacheWrite", label: "Cache write", num: true },
    { key: "input", label: "Input", num: true },
    { key: "output", label: "Output", num: true },
    { key: "context", label: "Context", num: true },
    { key: "lastSeen", label: "Last seen", num: false },
  ];

  function sessionRowData(s) {
    let input = 0;
    let output = 0;
    let cacheRead = 0;
    let cacheWrite = 0;
    const accSet = new Set();
    let clientLabel = "claude-code";
    (s.models || []).forEach(function (m) {
      const t = m.tokens || {};
      input += t.input || 0;
      output += t.output || 0;
      cacheRead += t.cache_read || 0;
      cacheWrite += t.cache_creation || 0;
      if (m.account) accSet.add(m.account.name || "#" + m.account.id);
      if (m.model && String(m.model).toLowerCase().includes("codex")) clientLabel = "codex";
    });
    const context = input + cacheRead + cacheWrite;
    return {
      raw: s,
      session: s.title || s.id.slice(0, 10),
      conv: s.conversations || 0,
      client: clientLabel,
      project: projectName(s.folder),
      accounts: Array.from(accSet).join(", ") || "—",
      req: s.requests || 0,
      cacheRead: cacheRead,
      cacheWrite: cacheWrite,
      input: input,
      output: output,
      context: context,
      lastSeen: Date.parse(s.last_seen) || 0,
      lastSeenIso: s.last_seen,
    };
  }

  function syncSelectOptions(selectEl, values, allLabel, current) {
    clear(selectEl);
    selectEl.appendChild(el("option", null, allLabel)).value = "";
    values.forEach(function (v) {
      const opt = el("option", null, v);
      opt.value = v;
      selectEl.appendChild(opt);
    });
    selectEl.value = values.includes(current) ? current : "";
  }

  function renderSessions() {
    const headRow = document.getElementById("sessions-head");
    const body = document.getElementById("sessions-body");
    const hint = document.getElementById("sessions-hint");
    const projSel = document.getElementById("filter-project");
    const clientSel = document.getElementById("filter-client");
    if (!headRow || !body) return;

    const allRows = state.sessions.map(sessionRowData);

    const projects = Array.from(new Set(allRows.map(function (r) { return r.project; }))).sort();
    const clients = Array.from(new Set(allRows.map(function (r) { return r.client; }))).sort();
    if (projSel) syncSelectOptions(projSel, projects, "All projects", state.filterProject);
    if (clientSel) syncSelectOptions(clientSel, clients, "All clients", state.filterClient);

    clear(headRow);
    SESSION_COLUMNS.forEach(function (col) {
      const arrow = state.sortCol === col.key ? (state.sortDir === "asc" ? " ▲" : " ▼") : "";
      const th = el("th", "sortable" + (col.num ? " num" : ""), col.label + arrow);
      th.addEventListener("click", function () {
        if (state.sortCol === col.key) {
          state.sortDir = state.sortDir === "asc" ? "desc" : "asc";
        } else {
          state.sortCol = col.key;
          state.sortDir = col.num || col.key === "lastSeen" ? "desc" : "asc";
        }
        renderSessions();
      });
      headRow.appendChild(th);
    });

    const filtered = allRows.filter(function (r) {
      if (state.filterProject && r.project !== state.filterProject) return false;
      if (state.filterClient && r.client !== state.filterClient) return false;
      return true;
    });

    filtered.sort(function (a, b) {
      const av = a[state.sortCol];
      const bv = b[state.sortCol];
      let cmp;
      if (typeof av === "number" && typeof bv === "number") cmp = av - bv;
      else cmp = String(av).localeCompare(String(bv));
      return state.sortDir === "asc" ? cmp : -cmp;
    });

    if (hint) {
      hint.textContent = "Showing " + filtered.length + " of " + allRows.length;
    }

    clear(body);
    if (filtered.length === 0) {
      const tr = el("tr");
      const td = el("td", "meta", "No matching sessions.");
      td.colSpan = SESSION_COLUMNS.length;
      tr.appendChild(td);
      body.appendChild(tr);
      return;
    }

    filtered.forEach(function (r) {
      const tr = el("tr", r.raw.active ? "" : "inactive");
      const sessionCell = el("td");
      sessionCell.appendChild(el("span", null, r.session));
      if ((r.raw.starved || 0) > 0) {
        sessionCell.appendChild(document.createTextNode(" "));
        sessionCell.appendChild(el("span", "pill pill-danger", "starved " + r.raw.starved));
      }
      tr.appendChild(sessionCell);
      tr.appendChild(el("td", "num", formatInt(r.conv)));
      tr.appendChild(el("td", null, r.client));
      tr.appendChild(el("td", null, r.project));
      tr.appendChild(el("td", null, r.accounts));
      tr.appendChild(el("td", "num", formatInt(r.req)));
      tr.appendChild(el("td", "num", formatCompact(r.cacheRead)));
      tr.appendChild(el("td", "num", formatCompact(r.cacheWrite)));
      tr.appendChild(el("td", "num", formatCompact(r.input)));
      tr.appendChild(el("td", "num", formatCompact(r.output)));
      tr.appendChild(el("td", "num", formatCompact(r.context)));
      tr.appendChild(el("td", null, formatRelative(r.lastSeenIso)));
      body.appendChild(tr);
    });
  }

  function renderAll() {
    renderTopbar();
    renderBanners();
    renderAccounts();
    renderRouting();
    renderUsage();
    renderSessions();
  }

  async function runReload() {
    try {
      await apiFetch("/v1/server/reload", { method: "POST" });
      setGlobalNotice("Configuration reloaded.", "info");
      await refreshAll();
    } catch (err) {
      setGlobalNotice("Reload failed: " + err.message, "danger");
    }
  }

  async function runProbe() {
    try {
      await apiFetch("/v1/probe", { method: "POST" });
      setGlobalNotice("Quota probe finished.", "info");
      await refreshAll();
    } catch (err) {
      setGlobalNotice("Probe failed: " + err.message, "danger");
    }
  }

  async function runThreshold(percent) {
    const ratio = percent / 100;
    if (!Number.isFinite(ratio) || ratio <= 0 || ratio > 1) {
      setGlobalNotice("Switch threshold must be between 1% and 100%.", "danger");
      return;
    }
    const existing = (state.server && state.server.thresholds) || {};
    const extraBuckets = Object.keys(existing).filter(function (k) { return k !== "default"; });
    if (extraBuckets.length > 0) {
      const ok = window.confirm(
        "Setting a single pool threshold will drop per-bucket overrides (" + extraBuckets.join(", ") + "). Continue?"
      );
      if (!ok) return;
    }
    try {
      await apiFetch("/v1/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          edits: [{ edit: "switch_threshold", ratio: ratio }],
        }),
      });
      setGlobalNotice("Switch threshold updated to " + percent + "%.", "info");
      await refreshAll();
    } catch (err) {
      setGlobalNotice("Threshold update failed: " + err.message, "danger");
    }
  }

  async function runSwitch(account) {
    try {
      const reply = await apiFetch("/v1/accounts/" + account.id + "/switch", { method: "POST" });
      let msg = "Switched to " + account.name + ".";
      let level = "info";
      if (reply && reply.outranked_by) {
        msg = "Switched to " + account.name + ", but outranked by " + (reply.outranked_by.name || "#" + reply.outranked_by.id) + ".";
        level = "warn";
      } else if (reply && reply.reason) {
        msg = "Switched to " + account.name + " (currently " + reply.reason + ").";
        level = "warn";
      }
      setCardNotice(account.id, msg, level);
      await refreshAll();
    } catch (err) {
      setCardNotice(account.id, "Switch failed: " + err.message, "danger");
    }
  }

  async function runEnableDisable(account, enable) {
    try {
      const verb = enable ? "enable" : "disable";
      await apiFetch("/v1/accounts/" + account.id + "/" + verb, { method: "POST" });
      setCardNotice(account.id, enable ? "Account enabled." : "Account disabled.", "info");
      await refreshAll();
    } catch (err) {
      setCardNotice(account.id, "Update failed: " + err.message, "danger");
    }
  }

  async function runCordon(account, cordon) {
    if (cordon && eligibleInProvider(account.provider, account.id) === 0) {
      const ok = window.confirm(
        "Cordoning " + account.name + " leaves 0 other eligible " + providerLabel(account.provider) + " accounts in service. Continue?"
      );
      if (!ok) return;
    }
    try {
      const verb = cordon ? "cordon" : "uncordon";
      const reply = await apiFetch("/v1/accounts/" + account.id + "/" + verb, { method: "POST" });
      if (cordon) {
        const left = reply && typeof reply.in_service === "number" ? reply.in_service : null;
        const msg = left === 0
          ? "Cordoned — 0 accounts remain in service."
          : "Cordoned (" + (reply ? reply.remaining : 0) + " draining, " + (left !== null ? left : "?") + " in service).";
        setCardNotice(account.id, msg, left === 0 ? "warn" : "info");
      } else {
        setCardNotice(account.id, "Uncordoned.", "info");
      }
      await refreshAll();
    } catch (err) {
      setCardNotice(account.id, "Cordon update failed: " + err.message, "danger");
    }
  }

  async function runPriority(account, place) {
    try {
      await apiFetch("/v1/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          edits: [{ edit: "priority", account: account.id, place: place }],
        }),
      });
      setCardNotice(account.id, place === "first" ? "Moved to top priority." : "Moved to lowest priority.", "info");
      await refreshAll();
    } catch (err) {
      setCardNotice(account.id, "Priority update failed: " + err.message, "danger");
    }
  }

  function wireEvents() {
    applyTheme(getTheme());

    const themeBtn = document.getElementById("btn-theme");
    if (themeBtn) {
      themeBtn.addEventListener("click", function () {
        const next = THEMES[(THEMES.indexOf(getTheme()) + 1) % THEMES.length];
        applyTheme(next);
      });
    }

    const keyBtn = document.getElementById("btn-key");
    if (keyBtn) {
      keyBtn.addEventListener("click", function () {
        openKeyModal("Configure the Bearer API key sent to this control listener.");
      });
    }

    const keyForm = document.getElementById("key-form");
    if (keyForm) {
      keyForm.addEventListener("submit", function (ev) {
        ev.preventDefault();
        const input = document.getElementById("key-input");
        setApiKey(input ? input.value.trim() : "");
        closeKeyModal();
        refreshAll();
        connectSse();
      });
    }

    const clearBtn = document.getElementById("btn-key-clear");
    if (clearBtn) {
      clearBtn.addEventListener("click", function () {
        setApiKey("");
        const input = document.getElementById("key-input");
        if (input) input.value = "";
        closeKeyModal();
        refreshAll();
        connectSse();
      });
    }

    const cancelBtn = document.getElementById("btn-key-cancel");
    if (cancelBtn) {
      cancelBtn.addEventListener("click", closeKeyModal);
    }

    const reloadBtn = document.getElementById("btn-reload");
    if (reloadBtn) reloadBtn.addEventListener("click", runReload);

    const probeBtn = document.getElementById("btn-probe");
    if (probeBtn) probeBtn.addEventListener("click", runProbe);

    const thresholdForm = document.getElementById("threshold-form");
    if (thresholdForm) {
      thresholdForm.addEventListener("submit", function (ev) {
        ev.preventDefault();
        const input = document.getElementById("threshold-input");
        runThreshold(Number(input ? input.value : 0));
      });
    }

    document.querySelectorAll(".seg-btn").forEach(function (btn) {
      btn.addEventListener("click", function () {
        const win = btn.getAttribute("data-window") || "total";
        state.usageWindow = win;
        document.querySelectorAll(".seg-btn").forEach(function (other) {
          other.classList.toggle("active", other === btn);
        });
        renderUsage();
      });
    });

    const projSel = document.getElementById("filter-project");
    if (projSel) {
      projSel.addEventListener("change", function () {
        state.filterProject = projSel.value;
        renderSessions();
      });
    }

    const clientSel = document.getElementById("filter-client");
    if (clientSel) {
      clientSel.addEventListener("change", function () {
        state.filterClient = clientSel.value;
        renderSessions();
      });
    }

    setInterval(pruneExpiredNotices, 5000);
  }

  wireEvents();
  refreshAll();
  connectSse();
})();
