// Destination page for the car. Plain DOM APIs only: every server value is
// written with textContent, never as HTML.
(() => {
  "use strict";

  const TOKEN_KEY = "carlink.token";
  const SESSION_KEY = "carlink.session";
  const SUGGEST_DEBOUNCE_MS = 300;

  const $ = (id) => document.getElementById(id);
  const show = (el, on) => { el.hidden = !on; };

  // A place the phone picked from the suggestions or the recents. Sent with
  // the coordinates so the car does not geocode the text again. Cleared as
  // soon as the text is edited by hand.
  let picked = null;

  function token() { return localStorage.getItem(TOKEN_KEY); }

  function sessionId() {
    let s = sessionStorage.getItem(SESSION_KEY);
    if (!s) {
      s = (crypto.randomUUID ? crypto.randomUUID() : String(Date.now()));
      sessionStorage.setItem(SESSION_KEY, s);
    }
    return s;
  }

  function fail(message) {
    $("error").textContent = message;
    show($("error"), true);
  }

  function clearError() { show($("error"), false); }

  async function api(method, path, body) {
    const headers = { "Accept": "application/json" };
    if (body !== undefined) headers["Content-Type"] = "application/json";
    if (token()) headers["Authorization"] = "Bearer " + token();
    const res = await fetch(path, {
      method,
      headers,
      body: body === undefined ? undefined : JSON.stringify(body),
      credentials: "omit",
      cache: "no-store",
    });
    let data = null;
    try { data = await res.json(); } catch (_) { data = null; }
    if (res.status === 401 && path !== "/api/v1/pair") {
      localStorage.removeItem(TOKEN_KEY);
      showPairing();
    }
    if (!res.ok) {
      const err = new Error((data && data.error) || ("Request failed (" + res.status + ")"));
      err.status = res.status;
      err.data = data;
      throw err;
    }
    return data;
  }

  function showPairing() {
    show($("send"), false);
    show($("pair"), true);
    $("code").focus();
  }

  function showSend() {
    show($("pair"), false);
    show($("send"), true);
    loadStatus();
    loadRecents();
    $("input").focus();
  }

  $("pair-form").addEventListener("submit", async (ev) => {
    ev.preventDefault();
    clearError();
    try {
      const reply = await api("POST", "/api/v1/pair", {
        code: $("code").value.trim(),
        device: $("device").value.trim(),
      });
      localStorage.setItem(TOKEN_KEY, reply.token);
      $("code").value = "";
      showSend();
    } catch (e) {
      fail(e.message);
    }
  });

  let debounce = null;
  $("input").addEventListener("input", () => {
    picked = null;
    clearTimeout(debounce);
    debounce = setTimeout(suggest, SUGGEST_DEBOUNCE_MS);
  });

  function choose(label, place) {
    $("input").value = label;
    picked = place;
    $("suggestions").replaceChildren();
    $("input").focus();
  }

  async function suggest() {
    const q = $("input").value.trim();
    const list = $("suggestions");
    list.replaceChildren();
    if (q.length < 3) return;
    try {
      const rows = await api("GET", "/api/v1/suggest?q=" + encodeURIComponent(q) + "&session=" + encodeURIComponent(sessionId()));
      (rows || []).forEach((row) => {
        const li = document.createElement("li");
        const btn = document.createElement("button");
        btn.type = "button";
        const title = document.createElement("span");
        title.textContent = row.title || "Place";
        btn.appendChild(title);
        if (row.subtitle) {
          const sub = document.createElement("small");
          sub.textContent = row.subtitle;
          btn.appendChild(sub);
        }
        btn.addEventListener("click", () => {
          const label = row.title || "";
          // Only a row with coordinates is sent as a point; otherwise the
          // text is sent and the car looks it up.
          const place = row.location
            ? { lat: row.location.lat, lon: row.location.lon, label }
            : null;
          choose(label, place);
        });
        li.appendChild(btn);
        list.appendChild(li);
      });
    } catch (e) {
      fail(e.message);
    }
  }

  $("send-form").addEventListener("submit", async (ev) => {
    ev.preventDefault();
    clearError();
    const submitter = ev.submitter;
    const action = submitter && submitter.value ? submitter.value : "navigate";
    const body = {
      input: $("input").value.trim(),
      app: $("app").value,
      action,
      sent_at: new Date().toISOString(),
      source: "web",
    };
    if (picked && picked.label === body.input) {
      body.lat = picked.lat;
      body.lon = picked.lon;
      body.label = picked.label;
    }
    if (!body.input) { fail("Type an address or paste a link first."); return; }
    let out = null;
    try {
      out = await api("POST", "/api/v1/destination", body);
    } catch (e) {
      // A queued send is answered 503 with the outcome in the body: it is
      // kept on the car and is not an error for the owner.
      if (e.status === 503 && e.data && e.data.status === "queued") {
        out = e.data;
      } else {
        // Keep the typed text so the owner can try again.
        fail(e.message);
        return;
      }
    }
    showOutcome(out);
    if (out.status === "failed") return;
    $("input").value = "";
    picked = null;
    $("suggestions").replaceChildren();
    loadRecents();
  });

  function showOutcome(out) {
    const label = out.label || "";
    if (out.status === "failed") {
      fail(out.reason || "The car could not start that route.");
      return;
    }
    $("result").textContent = resultText(out.status, label, out.reason);
  }

  function resultText(status, label, reason) {
    switch (status) {
      case "started": return "Navigating to " + label + ".";
      case "pending_confirm": return "Tap Go on the car screen to start " + label + ".";
      case "needs_tap": return "Tap Go on the car screen to start " + label + ".";
      case "saved": return "Saved " + label + ".";
      case "needs_choice": return "Choose the right match on the car screen.";
      case "queued": return (reason || "The navigation app is starting") + ". " + label + " will show on the car.";
      case "preview": return "Showing " + label + " on the car.";
      default: return "Sent " + label + ".";
    }
  }

  async function loadStatus() {
    const line = $("status");
    try {
      const s = await api("GET", "/api/v1/status");
      const parts = [s.waydroid ? "Navigation ready" : "Navigation starting"];
      if (s.navigating && s.destination) parts.push("navigating to " + s.destination);
      line.textContent = parts.join(", ") + ".";
      show(line, true);
    } catch (_) {
      show(line, false);
    }
  }

  async function loadRecents() {
    const list = $("recents");
    list.replaceChildren();
    try {
      const rows = await api("GET", "/api/v1/destinations?limit=10");
      (rows || []).forEach((row) => {
        const li = document.createElement("li");
        const btn = document.createElement("button");
        btn.type = "button";
        btn.textContent = row.label || "Destination";
        btn.addEventListener("click", () => {
          const place = row.coords
            ? { lat: row.coords.lat, lon: row.coords.lon, label: row.label || "" }
            : null;
          choose(row.label || "", place);
        });
        li.appendChild(btn);
        list.appendChild(li);
      });
    } catch (e) {
      fail(e.message);
    }
  }

  if (token()) {
    showSend();
  } else {
    showPairing();
  }
})();
