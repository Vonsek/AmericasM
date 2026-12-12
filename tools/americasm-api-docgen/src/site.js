// AmericasM Static Docs Site — Strict CSP safe (textContent/createElement only).
(function () {
  "use strict";

  // 1. Mobile sidebar toggle
  var menuToggle = document.getElementById("menuToggle");
  var sidebar = document.getElementById("sidebar");
  if (menuToggle && sidebar) {
    menuToggle.addEventListener("click", function () {
      var isOpen = sidebar.classList.toggle("open");
      menuToggle.setAttribute("aria-expanded", isOpen ? "true" : "false");
    });
    document.addEventListener("keydown", function (ev) {
      if (ev.key === "Escape" && sidebar.classList.contains("open")) {
        sidebar.classList.remove("open");
        menuToggle.setAttribute("aria-expanded", "false");
        menuToggle.focus();
      }
    });
  }

  // Keep the original headings for screen readers. Narrow tables also show each
  // name next to its value so a row can wrap without splitting its columns.
  document.querySelectorAll(".table-wrap table").forEach(function (table) {
    var headers = table.querySelectorAll("thead th");
    if (!headers.length) return;
    table.querySelectorAll("tbody tr").forEach(function (row) {
      Array.from(row.cells).forEach(function (cell, index) {
        if (headers[index]) cell.dataset.label = headers[index].textContent.trim();
        if (cell.childNodes.length > 1) {
          var value = document.createElement("span");
          value.append(...cell.childNodes);
          cell.appendChild(value);
        }
      });
    });
    table.classList.add("labeled");
  });

  // 2. Copy-to-clipboard buttons on code blocks (createElement + textContent only)
  var codeBlocks = document.querySelectorAll("pre");
  for (var i = 0; i < codeBlocks.length; i++) {
    (function (pre) {
      var codeEl = pre.querySelector("code");
      if (!codeEl) return;
      var btn = document.createElement("button");
      btn.type = "button";
      btn.className = "copy-btn";
      btn.textContent = "Copy";
      btn.addEventListener("click", function () {
        var text = codeEl.textContent || "";
        function report(message) {
          btn.textContent = message;
          window.setTimeout(function () { btn.textContent = "Copy"; }, 1800);
        }
        function selectText() {
          var selection = window.getSelection();
          if (selection) selection.selectAllChildren(codeEl);
          report("Copy manually");
        }
        if (!navigator.clipboard || !navigator.clipboard.writeText) {
          selectText();
          return;
        }
        navigator.clipboard.writeText(text).then(function () {
          report("Copied");
        }, selectText);
      });
      pre.appendChild(btn);
    })(codeBlocks[i]);
  }

  // 3. Live API search & side filter on api.html
  var searchInput = document.getElementById("apiSearch");
  var countEl = document.getElementById("apiCount");
  var pills = document.querySelectorAll("[data-side-filter]");
  var items = document.querySelectorAll("[data-api-item]");
  var categories = document.querySelectorAll("[data-api-category], .export-group");

  if (searchInput && items.length > 0) {
    var activeSide = "all";
    var links = document.querySelectorAll(".cat-jump a");
    var empty = document.getElementById("noResults");
    var clear = document.getElementById("clearFilters");

    var applyFilter = function () {
      var query = (searchInput.value || "").trim().toLowerCase();
      var visible = 0;

      for (var idx = 0; idx < items.length; idx++) {
        var el = items[idx];
        var side = el.getAttribute("data-side") || "shared";
        var haystack = el.getAttribute("data-search") || "";
        var sideMatch = activeSide === "all" || side === activeSide;
        var textMatch = query === "" || haystack.indexOf(query) !== -1;
        var show = sideMatch && textMatch;
        el.hidden = !show;
        if (show) visible += 1;
      }

      for (var c = 0; c < categories.length; c++) {
        var sec = categories[c];
        var secItems = sec.querySelectorAll("[data-api-item]");
        var anyVisible = false;
        for (var j = 0; j < secItems.length; j++) {
          if (!secItems[j].hidden) {
            anyVisible = true;
            break;
          }
        }
        sec.hidden = !anyVisible;
      }

      for (var n = 0; n < links.length; n++) {
        var section = document.getElementById(links[n].hash.slice(1));
        links[n].hidden = !section || section.hidden;
      }
      if (empty) empty.hidden = visible !== 0;
      if (countEl) {
        countEl.textContent = "Showing " + visible + " of " + items.length + " entries";
      }
    };

    if (clear) clear.addEventListener("click", function () {
      searchInput.value = "";
      document.querySelector('[data-side-filter="all"]').click();
      searchInput.focus();
    });
    searchInput.addEventListener("input", applyFilter);
    for (var p = 0; p < pills.length; p++) {
      (function (pill) {
        pill.setAttribute("aria-pressed", String(pill.classList.contains("active")));
        pill.addEventListener("click", function () {
          activeSide = pill.getAttribute("data-side-filter") || "all";
          for (var k = 0; k < pills.length; k++) {
            pills[k].setAttribute("aria-pressed", String(pills[k] === pill));
            pills[k].classList.toggle("active", pills[k] === pill);
          }
          applyFilter();
        });
      })(pills[p]);
    }

    applyFilter();
  }
})();
