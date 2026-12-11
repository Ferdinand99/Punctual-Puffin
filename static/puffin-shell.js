/* Punctual Puffin: how many things need a look, beside "Needs a look" in the
   side menu. Added after the kit's shell.js (see src/shell.rs), so it runs on
   every page with the side menu, the kit's included. The number comes from
   /review/count; nothing is shown for none or when the request fails. A
   boosted page change brings a new menu, so it asks again then (the number
   changes when something is approved). */
(function () {
  var d = document;
  var asking = false;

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

  d.addEventListener("DOMContentLoaded", ask);
  d.addEventListener("htmx:afterSettle", function (e) {
    /* Only a new page brings a new menu; a swap inside the page keeps it. */
    if (e.target === d.body || (e.detail && e.detail.boosted)) ask();
  });
  window.addEventListener("pageshow", function (e) {
    if (e.persisted) ask();
  });
})();
