// Runs before first paint so platform styles never flash.
document.documentElement.dataset.os = /Mac/.test(navigator.userAgent)
  ? "macos"
  : /Windows/.test(navigator.userAgent)
    ? "windows"
    : "linux";
