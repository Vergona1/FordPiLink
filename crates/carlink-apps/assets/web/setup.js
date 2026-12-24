// The setup view: keys, Spotify, the state of the car and the paired browsers.
// app.js starts it and gives it the API calls. Every server value is written
// with textContent, never as HTML.
(() => {
  "use strict";

  const REFRESH_MS = 5000;
  // A phone that wants to pair waits only 30 seconds.
  const PAIRING_MS = 1500;

  const KEYS = [
    { name: "openai", title: "OpenAI", use: "The voice assistant.", test: true },
    { name: "google", title: "Google Places", use: "Better place search. Optional." },
    { name: "mapbox", title: "Mapbox", use: "Another place search. Optional." },
  ];

  const $ = (id) => document.getElementById(id);
  const show = (el, on) => { el.hidden = !on; };

  function make(tag, text) {
    const el = document.createElement(tag);
    if (text !== undefined) el.textContent = text;
    return el;
  }

  function button(text, act) {
    const el = make("button", text);
    el.type = "button";
    el.addEventListener("click", act);
    return el;
  }

  // `page` has get(path), change(action, value), canSeal(), fail(text) and
  // clearError().
  globalThis.carlinkSetup = (page) => {
    let timer = null;
    let open = false;
    let pairing = false;
    let asking = null;
    let mine = "";
    let allowed = false;
    // The message on the page is that the car did not answer.
    let unanswered = false;
    const keyRows = {};

    function done(text) {
      $("setup-done").textContent = text;
      show($("setup-done"), true);
    }

    // Runs one change with its button off, then shows the new state.
    async function act(el, work) {
      page.clearError();
      unanswered = false;
      show($("setup-done"), false);
      el.disabled = true;
      try {
        await work();
      } catch (e) {
        page.fail(e.message);
      }
      el.disabled = false;
      await refresh();
    }

    function keyRow(spec) {
      const box = make("div");
      box.className = "key";
      const id = "key-" + spec.name;
      const state = make("p");
      const label = make("label", "New " + spec.title + " key");
      label.htmlFor = id;
      const input = make("input");
      input.id = id;
      input.type = "password";
      input.maxLength = 400;
      input.autocomplete = "off";
      input.setAttribute("autocapitalize", "off");
      input.spellcheck = false;
      const peek = button("Show", () => {
        const hidden = input.type === "password";
        input.type = hidden ? "text" : "password";
        peek.textContent = hidden ? "Hide" : "Show";
        peek.setAttribute("aria-pressed", String(hidden));
      });
      peek.setAttribute("aria-pressed", "false");
      const field = make("div");
      field.className = "field";
      field.append(input, peek);

      const save = button("Save", () => act(save, async () => {
        const value = input.value.trim();
        if (!value) throw new Error("Paste the key first.");
        await page.change("key", { name: spec.name, value });
        input.value = "";
        if (input.type === "text") peek.click();
        done(spec.title + " key saved.");
      }));
      const remove = button("Remove", () => {
        if (!confirm("Remove the " + spec.title + " key from the car?")) return;
        act(remove, async () => {
          await page.change("key", { name: spec.name, value: null });
          done(spec.title + " key removed.");
        });
      });
      const row = make("div");
      row.className = "row";
      row.append(save, remove);
      let test = null;
      if (spec.test) {
        test = button("Test", () => act(test, async () => {
          const reply = await page.change("key-test", {});
          if (reply.result === "ok") done(reply.message);
          else page.fail(reply.message);
        }));
        row.append(test);
      }
      box.append(make("h3", spec.title), make("p", spec.use), state, label, field, row);
      keyRows[spec.name] = { state, remove, test };
      return box;
    }

    KEYS.forEach((spec) => $("keys").append(keyRow(spec)));

    const SIGN_IN = {
      signed_in: "signed in",
      signed_out: "not signed in",
      in_progress: "waiting for the sign-in",
      unavailable: "not available",
    };

    function showSpotify(s) {
      const player = s.connect_device;
      $("player-state").textContent = "Player in the car: " + (SIGN_IN[player] || player) + ".";
      $("player-help").textContent =
        "To play in the car, or to sign in with another account: put this phone on the Wi-Fi of the car, open the Spotify app, play a song, tap the device symbol and pick \"" +
        s.device_name + "\". Nothing has to be typed. It needs Spotify Premium.";
      show($("player-help"), player !== "unavailable");
      const web = "Library: " + (SIGN_IN[s.web_api] || s.web_api) + ".";
      $("spotify-detail").textContent = s.detail ? s.detail + "." : "";
      show($("spotify-detail"), Boolean(s.detail));
      $("library-state").textContent = web;
      $("redirect-uri").textContent = s.redirect_uri;
      if (document.activeElement !== $("client-id") && !$("client-id").dataset.edited) {
        $("client-id").value = s.client_id || "";
      }
      $("library-start").disabled = !allowed || !s.client_id;
      // Also after a phone threw this page away while Spotify was in front.
      [["player", player], ["library", s.web_api]].forEach(([id, state]) => {
        show($(id + "-finish"), allowed && state === "in_progress");
        show($(id + "-open"), $(id + "-link").hasAttribute("href"));
      });
      show($("player-other"), player !== "unavailable");
      show($("player-start"), player !== "unavailable");
    }

    function showCar(car) {
      pairing = Boolean(car && car.pairing_phone);
      asking = (car && car.phone_asks) || null;
      show($("phone-asks"), Boolean(asking) && allowed);
      if (asking) {
        $("phone-name").textContent = asking.name;
        $("phone-code").textContent = asking.code;
      }
      const list = $("car");
      list.replaceChildren();
      const line = (name, value) => {
        if (value) list.append(make("dt", name), make("dd", value));
      };
      if (!car) {
        line("State", "The car is still starting.");
        return;
      }
      line("Link to the car", car.link);
      line("Phone", car.phone || "not connected");
      line("Wi-Fi", (car.wifi || "unknown") + (car.online ? "" : ", no internet"));
      if (typeof car.temperature_c === "number") line("Temperature", Math.round(car.temperature_c) + " °C");
      if (car.low_voltage) line("Power", "The supply voltage is too low. Use a stronger USB-C supply.");
      line("Version", car.version);
      show($("pair-phone-help"), car.pairing_phone);
      show($("hints-title"), car.hints.length > 0);
      $("hints").replaceChildren(...car.hints.map((h) => make("li", h)));
    }

    function showBrowsers(rows) {
      $("browsers").replaceChildren(...rows.map((b) => {
        const li = make("li");
        const self = b.device_id === mine;
        const remove = button("Remove", () => {
          const what = self ? "Remove this phone? You have to pair it again." : "Remove " + b.name + "?";
          if (!confirm(what)) return;
          act(remove, () => page.change("forget", { device_id: b.device_id }));
        });
        remove.disabled = !allowed;
        remove.setAttribute("aria-label", "Remove " + b.name);
        const since = new Date(b.created_unix_ms).toLocaleDateString();
        li.className = "row";
        li.append(make("span", b.name + (self ? " (this one)" : "") + ", since " + since), remove);
        return li;
      }));
    }

    async function refresh() {
      let state;
      try {
        state = await page.get("/api/v1/setup");
      } catch (e) {
        page.fail(e.message);
        unanswered = true;
        return;
      }
      if (unanswered) page.clearError();
      unanswered = false;
      mine = state.device_id;
      allowed = state.can_change && page.canSeal();
      show($("setup-look-only"), !allowed);
      document.querySelectorAll("#setup input, #setup button:not(#owner-upgrade)").forEach((el) => { el.disabled = !allowed; });
      state.keys.forEach((key) => {
        const row = keyRows[key.name];
        if (!row) return;
        row.state.textContent = key.stored ? "Stored: " + key.hint + "." : "Missing.";
        row.remove.disabled = !allowed || !key.stored;
        if (row.test) row.test.disabled = !allowed || !key.stored;
      });
      showSpotify(state.spotify);
      showCar(state.car);
      showBrowsers(state.browsers);
    }

    $("client-id").addEventListener("input", () => { $("client-id").dataset.edited = "1"; });

    $("client-form").addEventListener("submit", (ev) => {
      ev.preventDefault();
      act(ev.submitter || $("client-id"), async () => {
        const value = $("client-id").value.trim();
        await page.change("client-id", { value: value || null });
        delete $("client-id").dataset.edited;
        done(value ? "Client ID saved." : "Client ID removed.");
      });
    });

    // One Spotify sign-in: the page opens here, and its address comes back.
    function signIn(id, account, finished) {
      const start = $(id + "-start");
      const address = $(id + "-address");
      start.addEventListener("click", () => act(start, async () => {
        const reply = await page.change("spotify-start", { account });
        // Only an https page may come out of this.
        if (new URL(reply.url).protocol !== "https:") throw new Error("The car sent an odd address.");
        $(id + "-link").href = reply.url;
        address.value = "";
        show($(id + "-finish"), true);
      }));
      $(id + "-form").addEventListener("submit", (ev) => {
        ev.preventDefault();
        act(ev.submitter || address, async () => {
          const text = address.value.trim();
          if (!text) throw new Error("Paste the address first.");
          await page.change("spotify-finish", { account, address: text });
          address.value = "";
          show($(id + "-finish"), false);
          done(finished);
        });
      });
    }

    signIn("player", "connect_device", "Spotify accepted the sign-in. The car keeps it.");
    signIn("library", "web_api", "Spotify library signed in.");

    $("pair-phone").addEventListener("click", () => act($("pair-phone"), async () => {
      await page.change("pair-phone", {});
      done("The car can be found over Bluetooth now.");
    }));

    [["phone-yes", true], ["phone-no", false]].forEach(([id, accept]) => {
      $(id).addEventListener("click", () => act($(id), async () => {
        if (!asking) return;
        await page.change("answer-phone", { code: asking.code, accept });
        done(accept ? "Approved. The phone connects now." : "Refused.");
      }));
    });

    // The car screen: a new picture about every second, and fingers on it.
    const screen = { on: false, timer: null, url: null, from: null };

    async function drawScreen() {
      clearTimeout(screen.timer);
      if (!screen.on || !open) return;
      if (!document.hidden) {
        try {
          const url = URL.createObjectURL(await page.picture("/api/v1/setup/screen"));
          $("screen-picture").src = url;
          if (screen.url) URL.revokeObjectURL(screen.url);
          screen.url = url;
        } catch (e) {
          page.fail(e.message);
          unanswered = true;
        }
      }
      clearTimeout(screen.timer);
      if (screen.on && open) screen.timer = setTimeout(drawScreen, 900);
    }

    function showScreen(on) {
      screen.on = on;
      show($("screen-box"), on);
      $("screen-show").textContent = on ? "Hide the car screen" : "Show the car screen";
      $("screen-show").setAttribute("aria-expanded", String(on));
      drawScreen();
    }

    // Sends one thing to the screen without the wait of `act`.
    async function toScreen(action, value) {
      page.clearError();
      try {
        await page.change(action, value);
      } catch (e) {
        page.fail(e.message);
      }
      setTimeout(drawScreen, 250);
    }

    function placeOn(ev) {
      const box = $("screen-picture").getBoundingClientRect();
      const share = (at, from, size) => Math.min(1, Math.max(0, (at - from) / size));
      return [share(ev.clientX, box.left, box.width), share(ev.clientY, box.top, box.height)];
    }

    $("screen-show").addEventListener("click", () => showScreen(!screen.on));
    $("screen-picture").addEventListener("pointerdown", (ev) => {
      ev.preventDefault();
      $("screen-picture").setPointerCapture(ev.pointerId);
      screen.from = placeOn(ev);
    });
    $("screen-picture").addEventListener("pointercancel", () => { screen.from = null; });
    $("screen-picture").addEventListener("pointerup", (ev) => {
      if (!screen.from || !allowed) return;
      const from = screen.from;
      const to = placeOn(ev);
      screen.from = null;
      const still = Math.hypot(to[0] - from[0], to[1] - from[1]) < 0.02;
      toScreen("screen-touch", { from, to: still ? from : to });
    });
    $("screen-form").addEventListener("submit", (ev) => {
      ev.preventDefault();
      const text = $("screen-text").value;
      if (!text) return;
      $("screen-text").value = "";
      if ($("screen-text").type === "text") $("screen-peek").click();
      toScreen("screen-text", { text });
    });
    $("screen-peek").addEventListener("click", () => {
      const hidden = $("screen-text").type === "password";
      $("screen-text").type = hidden ? "text" : "password";
      $("screen-peek").textContent = hidden ? "Hide" : "Show";
      $("screen-peek").setAttribute("aria-pressed", String(hidden));
    });
    [["screen-enter", "enter"], ["screen-delete", "backspace"], ["screen-home", "home"]].forEach(
      ([id, key]) => $(id).addEventListener("click", () => toScreen("screen-key", { key })));
    $("screen-store").addEventListener("click", () => act($("screen-store"), async () => {
      if (!screen.on) showScreen(true);
      await page.change("screen-key", { key: "store" });
    }));

    // Asks again and again while the view is open.
    async function follow() {
      clearTimeout(timer);
      if (!open) return;
      if (!document.hidden) await refresh();
      clearTimeout(timer);
      if (open) timer = setTimeout(follow, pairing ? PAIRING_MS : REFRESH_MS);
    }

    // Back from the settings of the phone: look at once.
    document.addEventListener("visibilitychange", () => { if (!document.hidden) follow(); });

    return {
      open() {
        open = true;
        unanswered = false;
        follow();
      },
      close() {
        open = false;
        clearTimeout(timer);
        showScreen(false);
      },
    };
  };
})();
