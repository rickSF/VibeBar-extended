(() => {
  let pref = "system";
  try {
    const raw = window.localStorage && window.localStorage.getItem("vibebar.appTheme");
    if (raw === "system" || raw === "light" || raw === "dark") {
      pref = raw;
    }
  } catch (_) {}

  const resolved =
    pref === "light" || pref === "dark"
      ? pref
      : window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches
        ? "dark"
        : "light";

  document.documentElement.dataset.theme = resolved;
  document.documentElement.dataset.themePref = pref;
})();
