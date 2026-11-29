(function () {
  try {
    var key = "codesetu-theme";
    var pref = localStorage.getItem(key) || "system";
    if (pref !== "dark" && pref !== "light" && pref !== "system") {
      pref = "system";
    }
    var resolved = pref;
    if (pref === "system") {
      resolved =
        window.matchMedia &&
        window.matchMedia("(prefers-color-scheme: light)").matches
          ? "light"
          : "dark";
    }
    document.documentElement.dataset.theme = resolved;
    document.documentElement.dataset.themePreference = pref;
    document.documentElement.style.colorScheme = resolved;
  } catch (e) {
    document.documentElement.dataset.theme = "dark";
    document.documentElement.style.colorScheme = "dark";
  }
})();
