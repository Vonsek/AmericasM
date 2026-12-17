// The panel's languages. AM_I18N_CATALOG (above) maps each language to { English: translation }.
// A sentence missing from a language stays in English. {0}, {1}... are filled in by t().
(function () {
  const LANGS = [
    ["en", "English"],
    ["sv", "Svenska"],
    ["pt-BR", "Português (BR)"],
    ["es", "Español"],
    ["de", "Deutsch"],
    ["fr", "Français"],
    ["pl", "Polski"]
  ];
  const SAVED = "americasm_lang";
  const ATTRS = ["placeholder", "title", "aria-label"];
  const SKIP = { SCRIPT: 1, STYLE: 1, CODE: 1, TEXTAREA: 1 };

  // "sv-SE" -> "sv", "pt" / "pt-PT" -> "pt-BR" (the only Portuguese we have), unknown -> "".
  function known(tag) {
    const t = String(tag || "").trim().toLowerCase().replace("_", "-");
    if (!t) { return ""; }
    for (const l of LANGS) {
      const primary = l[0].split("-")[0].toLowerCase();
      if (t === l[0].toLowerCase() || t === primary || t.indexOf(primary + "-") === 0) { return l[0]; }
    }
    return "";
  }
  function detect() {
    let fromLink = "";
    try { fromLink = known(new URLSearchParams(window.location.search).get("lang")); } catch (_) {}
    if (fromLink) {
      try { localStorage.setItem(SAVED, fromLink); } catch (_) {}
      return fromLink;
    }
    let saved = "";
    try { saved = known(localStorage.getItem(SAVED)); } catch (_) {}
    if (saved) { return saved; }
    const wanted = (navigator.languages && navigator.languages.length) ? navigator.languages : [navigator.language];
    for (const w of wanted) { const k = known(w); if (k) { return k; } }
    return "en";
  }

  let lang = detect();
  let table = {};
  let patterns = null;
  function use(l) {
    lang = l;
    table = (l !== "en" && AM_I18N_CATALOG[l]) || {};
    patterns = null;
    document.documentElement.lang = l;
  }
  use(lang);

  function fill(s, args) {
    return String(s).replace(/\{(\d+)\}/g, function (m, i) {
      const n = Number(i);
      return n < args.length && args[n] !== undefined ? String(args[n]) : m;
    });
  }
  // One of our sentences in the picked language, with {0}, {1}... filled in.
  function t(s) {
    const v = table[s];
    return fill(typeof v === "string" && v ? v : s, Array.prototype.slice.call(arguments, 1));
  }
  function escRe(s) { return s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"); }
  // A sentence the server wrote (health lines): the same sentence in the table, or a sentence
  // with {n} parts that matches it; the parts are looked up too ("5 min ago").
  function tx(s) {
    s = String(s);
    if (lang === "en" || !s) { return s; }
    if (typeof table[s] === "string" && table[s]) { return table[s]; }
    if (!patterns) {
      patterns = [];
      for (const k of Object.keys(table)) {
        if (!/\{\d+\}/.test(k) || !table[k]) { continue; }
        const order = (k.match(/\{\d+\}/g) || []).map(function (x) { return Number(x.slice(1, -1)); });
        const re = new RegExp("^" + k.split(/\{\d+\}/).map(escRe).join("(.+?)") + "$");
        patterns.push({ re: re, order: order, to: table[k], fixed: k.replace(/\{\d+\}/g, "").length });
      }
      // The longest fixed text first: "{0} min ago" before "{0} ago".
      patterns.sort(function (a, b) { return b.fixed - a.fixed; });
    }
    for (const p of patterns) {
      const m = p.re.exec(s);
      if (!m) { continue; }
      const args = [];
      p.order.forEach(function (n, j) { args[n] = tx(m[j + 1]); });
      return fill(p.to, args);
    }
    return s;
  }

  // Puts the words on the page. The English is kept, so switching language again works.
  const english = new WeakMap();
  const englishAttrs = new WeakMap();
  let englishTitle = null;
  function walk(n) {
    if (n.nodeType === 3) {
      const en = english.has(n) ? english.get(n) : n.nodeValue;
      const key = en.trim();
      if (!key || !/[A-Za-z]/.test(key)) { return; }
      const v = table[key];
      if (v || english.has(n)) {
        english.set(n, en);
        n.nodeValue = en.slice(0, en.indexOf(key)) + (v || key) + en.slice(en.indexOf(key) + key.length);
      }
      return;
    }
    if (n.nodeType !== 1 || SKIP[n.tagName]) { return; }
    let saved = englishAttrs.get(n);
    for (const a of ATTRS) {
      if (!n.hasAttribute(a)) { continue; }
      if (!saved) { saved = {}; englishAttrs.set(n, saved); }
      if (!(a in saved)) { saved[a] = n.getAttribute(a); }
      n.setAttribute(a, t(saved[a]));
    }
    if (n.hasAttribute("data-i18n")) {
      // A sentence with marked-up parts: "Open the {0} link..." with {0} = the <strong> element.
      let rec = english.get(n);
      if (!rec) {
        const kids = [];
        let tpl = "";
        for (const c of Array.prototype.slice.call(n.childNodes)) {
          if (c.nodeType === 3) { tpl += c.nodeValue; } else if (c.nodeType === 1) { tpl += "{" + kids.length + "}"; kids.push(c); }
        }
        rec = { tpl: tpl.replace(/\s+/g, " ").trim(), kids: kids };
        english.set(n, rec);
      }
      const out = table[rec.tpl] || rec.tpl;
      const parts = [];
      const re = /\{(\d+)\}/g;
      let last = 0;
      let m;
      while ((m = re.exec(out)) !== null) {
        parts.push(document.createTextNode(out.slice(last, m.index)));
        const kid = rec.kids[Number(m[1])];
        if (kid) { parts.push(kid); }
        last = re.lastIndex;
      }
      parts.push(document.createTextNode(out.slice(last)));
      n.replaceChildren.apply(n, parts);
      for (const kid of rec.kids) { walk(kid); }
      return;
    }
    for (const c of Array.prototype.slice.call(n.childNodes)) { walk(c); }
  }
  function apply() {
    if (englishTitle === null) { englishTitle = document.title; }
    document.title = t(englishTitle);
    walk(document.body);
  }

  function picker() {
    for (const sel of document.querySelectorAll("#lang-pick")) {
      sel.textContent = "";
      for (const l of LANGS) {
        const o = document.createElement("option");
        o.value = l[0];
        o.textContent = l[1];
        o.lang = l[0];
        sel.appendChild(o);
      }
      sel.value = lang;
      sel.addEventListener("change", function () {
        const k = known(sel.value) || "en";
        try { localStorage.setItem(SAVED, k); } catch (_) {}
        use(k);
        apply();
        window.dispatchEvent(new Event("am-lang"));
      });
    }
  }

  window.AMI18N = { t: t, tx: tx, lang: function () { return lang; }, languages: LANGS };
  picker();
  apply();
})();
