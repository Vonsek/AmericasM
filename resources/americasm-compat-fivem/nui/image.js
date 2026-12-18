"use strict";

// Page behind CreateRuntimeTextureFromImage: shows one image file of a resource, stretched to the
// page. ?src=<resource>/<path> names the file; only a resource's own files load.
(function () {
  var params = new URLSearchParams(window.location.search);
  var src = params.get("src") || "";
  var ok = /^[A-Za-z0-9_-]{1,64}\/[A-Za-z0-9_\-./ ]{1,400}$/.test(src) &&
    src.split("/").every(function (seg) { return seg !== "" && seg !== "." && seg !== ".."; });
  if (ok) {
    document.getElementById("runtime-image").src = "https://americasm-nui.local/" + src;
  }
})();
