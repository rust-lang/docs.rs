// Rustdoc keeps its settings in `localStorage`, which crate subdomains don't share.
// This copies them between `localStorage` and a cookie for the apex and all its subdomains.
//
// Has to run before rustdoc's `storage.js`, which applies the settings while the page loads,
// so don't load it with `async` or `defer`.
(function() {
    const PREFIX = "rustdoc-";
    const COOKIE = "rustdoc-settings=";
    const SETTINGS = [
        "auto-hide-large-items",
        "auto-hide-method-docs",
        "auto-hide-trait-implementations",
        "disable-shortcuts",
        "go-to-only-result",
        "hide-deprecated-items",
        "hide-modnav",
        "hide-sidebar",
        "hide-toc",
        "line-numbers",
        "preferred-dark-theme",
        "preferred-light-theme",
        "sans-serif-fonts",
        "theme",
        "use-system-theme",
        "word-wrap-source-code",
    ];
    const VALUES = ["true", "false", "light", "dark", "ayu"];

    const cookieDomain = document.currentScript.dataset.cookieDomain;

    // Any crate's docs can change the cookie, so only let known settings and values through.
    function isValid(name, value) {
        return SETTINGS.includes(name) && VALUES.includes(value);
    }

    function readCookie() {
        const cookie = document.cookie.split("; ").find(c => c.startsWith(COOKIE));
        const params = new URLSearchParams(cookie?.slice(COOKIE.length));
        return new Map([...params].filter(([name, value]) => isValid(name, value)));
    }

    function writeCookie(settings) {
        // With the system theme, rustdoc sets `theme` itself on each page load.
        if (settings.get("use-system-theme") !== "false") {
            settings.delete("theme");
        }
        if (settings.size === 0) {
            return;
        }
        const secure = window.location.protocol === "https:" ? "; Secure" : "";
        document.cookie = `${COOKIE}${new URLSearchParams([...settings])}` +
            `; Domain=${cookieDomain}; Path=/; SameSite=Lax; Max-Age=31536000${secure}`;
    }

    try {
        const settings = readCookie();
        for (const [name, value] of settings) {
            window.localStorage.setItem(PREFIX + name, value);
        }
        // Rustdoc does the same on its pages, but our own pages only read `theme`.
        if (settings.get("use-system-theme") === "true") {
            const isDark = window.matchMedia("(prefers-color-scheme: dark)").matches;
            const scheme = isDark ? "dark" : "light";
            const theme = settings.get(`preferred-${scheme}-theme`) ?? scheme;
            window.localStorage.setItem(`${PREFIX}theme`, theme);
        }
        // Take over settings from before we had the cookie, they only exist on the apex.
        if (window.location.hostname === cookieDomain) {
            for (const name of SETTINGS) {
                const value = window.localStorage.getItem(PREFIX + name);
                if (!settings.has(name) && isValid(name, value)) {
                    settings.set(name, value);
                }
            }
        }
        // Also renews the cookie: Safari only keeps cookies set by JS for 7 days.
        writeCookie(settings);
    } catch (ex) {
        console.error(`Failed to restore rustdoc settings: ${ex}`);
        return;
    }

    // Changes made by rustdoc, see ../templates/storage-change-detection.html for details
    window.addEventListener("message", ev => {
        const change = ev.data?.storage;
        if (ev.origin !== window.location.origin || !change?.key?.startsWith(PREFIX)) {
            return;
        }
        const name = change.key.slice(PREFIX.length);
        if (!isValid(name, change.value)) {
            return;
        }
        // Read again, another tab might have changed other settings.
        const settings = readCookie();
        settings.set(name, change.value);
        if (name === "use-system-theme" && change.value === "false") {
            // There's no event for `theme` when the user picks the one that was already active.
            const theme = window.localStorage.getItem(`${PREFIX}theme`);
            if (isValid("theme", theme)) {
                settings.set("theme", theme);
            }
        }
        writeCookie(settings);
    });
})();
