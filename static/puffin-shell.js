/* Punctual Puffin's touches on the side menu. Added after the kit's shell.js
   (see src/shell.rs), so it runs on every page with the side menu, the kit's
   included. A boosted page change brings a new menu, so everything is done
   again then.

   1. How many things need a look, beside "Needs a look". The number comes
      from /review/count; nothing is shown for none or when the request
      fails.
   2. What the organisation allows, from /org/current (asked once per page):
      - "Organisation", "Import" and the "Manage" heading are for the
        administrators of the organisation. The kit's menu can only tell
        editors from administrators of the instance, so the entries are
        hidden here. The pages ask for the role themselves, so this is the
        menu's tidiness, not the lock.
      - An instance administrator with more than one organisation gets a
        picker at the top of the menu. It is a plain form (a button sends
        it): a select that switched on every arrow key would move a keyboard
        user around without asking.
      - Away from their own organisation, a notice at the top of the page
        says whose organisation it is, and a button goes home. The server
        puts it in the page (src/scope.rs), so it is there without
        JavaScript; this script only builds it when it is missing.
      The answer is kept for the tab (sessionStorage), so a new page draws
      the menu at once; the fresh answer replaces it. The kept answer is
      dropped on a page without the menu (sign-in, setup), when signing out or
      switching, and when the answer is a redirect to the sign-in page. */
(function () {
  var d = document;
  var asking = false;
  var askingOrg = false;
  var KEY = "pf-org";
  var ORG_ONLY = ["/settings/org", "/settings/import"];

  function link() {
    return d.querySelector('.side-link[href="/review"]');
  }

  function show(n) {
    var a = link();
    if (!a) return;
    var old = a.querySelector(".side-count");
    if (old) old.remove();
    if (!(n > 0)) return;
    var badge = d.createElement("span");
    badge.className = "side-count";
    /* A hidden comma keeps the link's name apart from the number
       ("Needs a look, 2", not "Needs a look2"). */
    var sep = d.createElement("span");
    sep.className = "vh";
    sep.textContent = ", ";
    badge.appendChild(sep);
    badge.appendChild(d.createTextNode(n > 99 ? "99+" : String(n)));
    a.appendChild(badge);
  }

  function ask() {
    if (asking || !link() || !window.fetch) return;
    asking = true;
    fetch("/review/count", { credentials: "same-origin", headers: { Accept: "application/json" } })
      .then(function (r) {
        return r.ok ? r.json() : null;
      })
      .then(function (body) {
        if (body && typeof body.count === "number") show(body.count);
      })
      .catch(function () {
        /* offline or signed out: no number */
      })
      .then(function () {
        asking = false;
      });
  }

  /* --- The organisation ------------------------------------------------- */

  function el(tag, cls, text) {
    var e = d.createElement(tag);
    if (cls) e.className = cls;
    if (text) e.textContent = text;
    return e;
  }

  /* "Organisation", "Import" and the heading above them, for whoever does
     not administer the organisation. Without an answer, nothing is hidden. */
  function filter(info) {
    var hide = !!info && info.org_admin === false;
    for (var i = 0; i < ORG_ONLY.length; i++) {
      var a = d.querySelector('.side-link[href="' + ORG_ONLY[i] + '"]');
      var li = a && a.closest("li");
      if (li) li.hidden = hide;
    }
    var sections = d.querySelectorAll(".side-nav .side-section");
    for (var s = 0; s < sections.length; s++) {
      var section = sections[s];
      if (!section.querySelector("li[hidden]") && !section.hidden) continue;
      section.hidden = !section.querySelector("li:not([hidden])");
    }
  }

  function picker(info) {
    var old = d.querySelector(".side-org");
    if (old) old.remove();
    var side = d.getElementById("side");
    var nav = side && side.querySelector(".side-nav");
    if (!nav || !info || !info.choices || !info.choices.length) return;
    var form = el("form", "side-org");
    form.method = "post";
    form.action = "/org/switch";
    form.setAttribute("hx-boost", "false");
    var label = el("label", "side-org-label", info.label || "");
    label.htmlFor = "side-org-select";
    var select = el("select");
    select.id = "side-org-select";
    select.name = "org";
    for (var i = 0; i < info.choices.length; i++) {
      var c = info.choices[i];
      var option = el("option", "", c.name);
      option.value = String(c.id);
      option.selected = !!c.selected;
      select.appendChild(option);
    }
    var button = el("button", "btn btn-secondary btn-sm", info.switch || "");
    button.type = "submit";
    form.appendChild(label);
    form.appendChild(select);
    form.appendChild(button);
    side.insertBefore(form, nav);
  }

  function banner(info) {
    /* The server puts the notice in the page (no JavaScript needed), so there is
       nothing to build when it is there; it goes when the answer says the
       viewer is back home. */
    var old = d.querySelector("[data-pf-org-banner]");
    var main = d.getElementById("main");
    if (!main) return;
    /* No answer yet (or none at all): the page stays as the server made it. */
    if (!info) return;
    if (!info.foreign || !info.banner) {
      if (old) old.remove();
      return;
    }
    if (old) return;
    var box = el("div", "callout status-info pf-org-banner");
    box.setAttribute("data-pf-org-banner", "");
    var ns = "http://www.w3.org/2000/svg";
    var icon = d.createElementNS(ns, "svg");
    icon.setAttribute("class", "icon");
    icon.setAttribute("aria-hidden", "true");
    var use = d.createElementNS(ns, "use");
    use.setAttribute("href", "/static/icons.svg#info");
    icon.appendChild(use);
    var body = el("div", "callout-body");
    body.appendChild(el("p", "pf-org-banner-text", info.banner));
    if (info.back && info.home_id != null) {
      var form = el("form", "pf-org-back");
      form.method = "post";
      form.action = "/org/switch";
      form.setAttribute("hx-boost", "false");
      var home = el("input");
      home.type = "hidden";
      home.name = "org";
      home.value = String(info.home_id);
      var go = el("button", "btn btn-secondary btn-sm", info.back);
      go.type = "submit";
      form.appendChild(home);
      form.appendChild(go);
      body.appendChild(form);
    }
    box.appendChild(icon);
    box.appendChild(body);
    main.insertBefore(box, main.firstChild);
  }

  function draw(info) {
    filter(info);
    picker(info);
    banner(info);
  }

  function remembered() {
    try {
      return JSON.parse(sessionStorage.getItem(KEY));
    } catch (e) {
      return null;
    }
  }

  function remember(info) {
    try {
      if (info) sessionStorage.setItem(KEY, JSON.stringify(info));
      else sessionStorage.removeItem(KEY);
    } catch (e) {
      /* storage blocked: the answer is asked for again on every page */
    }
  }

  function askOrg() {
    /* A page without the menu (sign-in, setup) is where the next person
       comes in: nothing of the last answer is kept. */
    if (!d.getElementById("side")) {
      remember(null);
      return;
    }
    draw(remembered());
    if (askingOrg || !window.fetch) return;
    askingOrg = true;
    fetch("/org/current", { credentials: "same-origin", headers: { Accept: "application/json" } })
      .then(function (r) {
        var json = (r.headers.get("content-type") || "").indexOf("json") >= 0;
        if (r.ok && !r.redirected && json) return r.json();
        /* Signed out (a redirect to the sign-in page, or a refusal): nothing of
           the last answer applies, and nobody's menu is drawn. */
        remember(null);
        if (r.redirected || r.status === 401 || r.status === 403) draw(null);
        return undefined;
      })
      .then(function (info) {
        if (info === undefined) return;
        remember(info);
        draw(info);
      })
      .catch(function () {
        /* offline: the last answer stands */
      })
      .then(function () {
        askingOrg = false;
      });
  }

  function again() {
    ask();
    askOrg();
  }

  d.addEventListener("DOMContentLoaded", again);
  d.addEventListener("htmx:afterSettle", function (e) {
    /* Only a new page brings a new menu; a swap inside the page keeps it. */
    if (e.target === d.body || (e.detail && e.detail.boosted)) again();
  });
  d.addEventListener("submit", function (e) {
    /* Signing out takes the organisations' names with it, and a switch makes
       the last answer wrong at once. */
    var f = e.target;
    var action = f && f.getAttribute ? f.getAttribute("action") : "";
    if (action === "/logout" || action === "/org/switch") remember(null);
  });
  window.addEventListener("pageshow", function (e) {
    if (e.persisted) again();
  });
})();
