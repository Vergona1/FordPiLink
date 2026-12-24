// Pairing and the destination view; setup.js has the other one. Plain DOM APIs
// only: every server value is written with textContent, never as HTML.
(() => {
  "use strict";

  const TOKEN_KEY = "carlink.token";
  // Only after pairing by QR code: what seals changes (see seal.js).
  const DEVICE_KEY = "carlink.device";
  const SEAL_KEY = "carlink.key";
  const COUNTER_KEY = "carlink.counter";
  const SESSION_KEY = "carlink.session";
  const SUGGEST_DEBOUNCE_MS = 300;

  const $ = (id) => document.getElementById(id);
  const show = (el, on) => { el.hidden = !on; };

  // A place the phone picked from the suggestions or the recents. Sent with
  // the coordinates so the car does not geocode the text again, or with the
  // address behind a name such as "Home". Cleared as soon as the text is edited
  // by hand.
  let picked = null;

  function token() { return localStorage.getItem(TOKEN_KEY); }

  // Keeps what a pairing gave, or forgets everything.
  function remember(entries) {
    [TOKEN_KEY, DEVICE_KEY, SEAL_KEY, COUNTER_KEY].forEach((name) => localStorage.removeItem(name));
    Object.entries(entries).forEach(([name, value]) => localStorage.setItem(name, value));
  }

  // Sends a change so that nobody on the Wi-Fi can read or repeat it.
  async function change(action, value) {
    for (let again = true; ; again = false) {
      const last = Number(localStorage.getItem(COUNTER_KEY)) || 0;
      const counter = Math.max(last + 1, Date.now());
      localStorage.setItem(COUNTER_KEY, String(counter));
      const sealed = carlinkSeal.seal(
        localStorage.getItem(SEAL_KEY), action, localStorage.getItem(DEVICE_KEY),
        counter, JSON.stringify(value));
      try {
        return await api("POST", "/api/v1/setup/" + action, sealed);
      } catch (e) {
        if (e.status !== 409 || !again) throw e;
        // The car has seen a higher counter: go on from there, once.
        localStorage.setItem(COUNTER_KEY, String(e.data.counter));
      }
    }
  }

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

  const setup = carlinkSetup({
    get: (path) => api("GET", path),
    picture: async (path) => {
      const res = await fetch(path, {
        headers: { "Authorization": "Bearer " + token() }, credentials: "omit", cache: "no-store",
      });
      if (!res.ok) throw new Error("The car screen could not be read.");
      return res.blob();
    },
    change,
    canSeal: () => Boolean(localStorage.getItem(SEAL_KEY) && localStorage.getItem(DEVICE_KEY)),
    fail,
    clearError,
  });

  async function api(method, path, body) {
    const headers = { "Accept": "application/json" };
    if (body !== undefined) headers["Content-Type"] = "application/json";
    if (token()) headers["Authorization"] = "Bearer " + token();
    let res;
    try {
      res = await fetch(path, {
        method,
        headers,
        body: body === undefined ? undefined : JSON.stringify(body),
        credentials: "omit",
        cache: "no-store",
      });
    } catch (_) {
      throw new Error("The car does not answer. Is it on, and is this phone on its Wi-Fi or on Tailscale?");
    }
    let data = null;
    try { data = await res.json(); } catch (_) { data = null; }
    const forgotten = res.status === 401 && path !== "/api/v1/pair";
    if (forgotten) {
      remember({});
      showPairing();
    }
    if (!res.ok) {
      const err = new Error(forgotten
        ? "This phone is no longer paired with the car. Pair it again."
        : (data && data.error) || ("Request failed (" + res.status + ")"));
      err.status = res.status;
      err.data = data;
      throw err;
    }
    return data;
  }

  function view(name, title) {
    ["pair", "send", "setup"].forEach((id) => show($(id), id === name));
    show($("tabs"), name !== "pair");
    [["tab-send", "send"], ["tab-setup", "setup"]].forEach(([tab, id]) => {
      if (id === name) $(tab).setAttribute("aria-current", "page");
      else $(tab).removeAttribute("aria-current");
    });
    $("title").textContent = title;
    if (name === "setup") setup.open();
    else setup.close();
  }

  function showPairing() {
    view("pair", "Your car");
    // Over Tailscale the car may know this device as the owner's.
    offerOwner("owner");
  }

  function offerOwner(id) {
    api("GET", "/api/v1/pair").then(
      (ways) => show($(id), ways.owner === true),
      () => show($(id), false),
    );
  }

  // Keeps the key made from the secret, which is not needed again.
  function keep(reply, secret) {
    remember({
      [TOKEN_KEY]: reply.token,
      [DEVICE_KEY]: reply.device_id,
      [SEAL_KEY]: carlinkSeal.deviceKey(secret),
      [COUNTER_KEY]: "0",
    });
  }

  function showSend() {
    view("send", "Send a destination to the car");
    loadStatus();
    loadRecents();
  }

  function showSetup() {
    view("setup", "Set up the car");
    if (!localStorage.getItem(SEAL_KEY)) offerOwner("owner-upgrade");
  }

  $("tab-send").addEventListener("click", () => { clearError(); showSend(); });
  $("tab-setup").addEventListener("click", () => { clearError(); showSetup(); });

  // A name for the list of paired browsers; the owner can tell them apart.
  function ownName() {
    const agent = navigator.userAgent;
    const known = ["iPhone", "iPad", "Android", "Windows", "Mac", "Linux"].find((n) => agent.includes(n));
    return known || "Browser";
  }

  // The QR code opens this page with a one-time secret behind the "#". It is
  // taken out of the address before anything else and never sent: the page
  // proves that it has it and keeps a key made from it.
  async function pairByLink() {
    const secret = location.hash.slice(1);
    if (!secret) return false;
    history.replaceState(null, "", location.pathname);
    clearError();
    try {
      const reply = await api("POST", "/api/v1/pair", {
        proof: carlinkSeal.proof(secret),
        device: ownName(),
      });
      keep(reply, secret);
    } catch (e) {
      if (token()) showSetup();
      else showPairing();
      fail(e.message);
      return true;
    }
    showSetup();
    return true;
  }

  async function pairOwner() {
    clearError();
    try {
      const reply = await api("POST", "/api/v1/pair", { owner: true, device: ownName() });
      keep(reply, reply.secret);
      showSetup();
    } catch (e) {
      fail(e.message);
    }
  }
  $("owner-pair").addEventListener("click", pairOwner);
  $("owner-upgrade").addEventListener("click", pairOwner);

  $("pair-form").addEventListener("submit", async (ev) => {
    ev.preventDefault();
    clearError();
    try {
      const reply = await api("POST", "/api/v1/pair", {
        code: $("code").value.trim(),
        device: $("device").value.trim(),
      });
      remember({ [TOKEN_KEY]: reply.token });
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
      // Too fast for the car: the next pause in the typing asks again.
      if (e.status !== 429) fail(e.message);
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
      if (picked.query) body.input = picked.query;
      else {
        body.lat = picked.lat;
        body.lon = picked.lon;
      }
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
          const label = row.label || "";
          let place = null;
          if (row.coords) place = { lat: row.coords.lat, lon: row.coords.lon, label };
          else {
            // The address, or else the link that was shared.
            const query = row.query || (row.passthrough && row.passthrough.url);
            if (query) place = { query, label };
          }
          choose(label, place);
        });
        li.appendChild(btn);
        list.appendChild(li);
      });
    } catch (e) {
      fail(e.message);
    }
  }

  // A phone may scan the code while the page is still open in a tab.
  addEventListener("hashchange", pairByLink);

  pairByLink().then((handled) => {
    if (handled) return;
    if (token()) showSend();
    else showPairing();
  });
})();
