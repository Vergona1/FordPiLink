// The setup view: keys, Spotify, the state of the car and the paired browsers.
// app.js starts it and gives it the API calls. Every server value is written
// with textContent, never as HTML.
(() => {
  "use strict";

  const REFRESH_MS = 5000;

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
      let web = "Library: " + (SIGN_IN[s.web_api] || s.web_api) + ".";
      if (s.detail) web += " " + s.detail + ".";
      $("library-state").textContent = web;
      $("redirect-uri").textContent = s.redirect_uri;
      if (document.activeElement !== $("client-id") && !$("client-id").dataset.edited) {
        $("client-id").value = s.client_id || "";
      }
      $("library-start").disabled = !allowed || !s.client_id;
      if (s.web_api !== "in_progress") show($("library-finish"), false);
    }

    function showCar(car) {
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
      document.querySelectorAll("#setup input, #setup button").forEach((el) => { el.disabled = !allowed; });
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

    $("library-start").addEventListener("click", () => act($("library-start"), async () => {
      const reply = await page.change("spotify-start", {});
      // Only an https page may come out of this.
      if (new URL(reply.url).protocol !== "https:") throw new Error("The car sent an odd address.");
      $("library-link").href = reply.url;
      $("address").value = "";
      show($("library-finish"), true);
    }));

    $("address-form").addEventListener("submit", (ev) => {
      ev.preventDefault();
      act(ev.submitter || $("address"), async () => {
        const address = $("address").value.trim();
        if (!address) throw new Error("Paste the address first.");
        await page.change("spotify-finish", { address });
        $("address").value = "";
        show($("library-finish"), false);
        done("Spotify library signed in.");
      });
    });

    $("pair-phone").addEventListener("click", () => act($("pair-phone"), async () => {
      await page.change("pair-phone", {});
      done("The car can be found over Bluetooth now.");
    }));

    return {
      open() {
        unanswered = false;
        refresh();
        clearInterval(timer);
        timer = setInterval(() => { if (!document.hidden) refresh(); }, REFRESH_MS);
      },
      close() { clearInterval(timer); },
    };
  };
})();
