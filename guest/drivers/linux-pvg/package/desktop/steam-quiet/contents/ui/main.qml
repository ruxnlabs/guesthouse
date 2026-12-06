// SPDX-License-Identifier: GPL-2.0-or-later
//
// Guesthouse: Steam quiet while a game runs (a KWin script, Plasma 6; guesthouse-steam-quiet on|off).
// Steam's window (WM class "steam") keeps its web helper drawing even behind a game; under FEX that costs the Mac
// CPU (rig, cap 120, store page: 0.7-0.9 ms of guest CPU an image, ~10 % of the Mac's). A minimized Chromium
// window draws nothing. So: some seconds after a game window opens, minimize Steam's windows that are not
// minimized; when the last game window closes, restore the ones this script minimized.
// The wait matters: with Steam minimized while the game's Steam overlay starts, CS2 cost +4 ms an image (rig).
// A game: WM class steam_app_<id>, or one in the config key "games" (default "cs2"); key "delay" in seconds.
// It says what it did in the journal (console.warn: KDE hides info lines). KWin keeps a script's compiled QML
// until it restarts: a changed file takes effect at the next sign-in.
import QtQuick
import org.kde.kwin

Item {
    id: root
    property var ours: []
    function conf(key, fallback) {
        return (typeof KWin !== "undefined" && KWin.readConfig) ? KWin.readConfig(key, fallback) : fallback;
    }
    property var extra: String(conf("games", "cs2")).split(",").map(function (s) { return s.trim().toLowerCase(); })
    function cls(w) { return String(w.resourceClass || "").toLowerCase(); }
    function isGame(w) { var c = cls(w); return /^steam_app_\d+$/.test(c) || extra.indexOf(c) >= 0; }
    function windows() { var l = Workspace.stackingOrder, a = []; for (var i = 0; i < l.length; i++) a.push(l[i]); return a; }
    // KWin still lists a window while it tells of its removal: count the others.
    function games(gone) { return windows().filter(function (w) { return w !== gone && isGame(w); }).length; }
    function quiet() {
        if (games() === 0) return;
        windows().forEach(function (w) {
            if (cls(w) === "steam" && w.normalWindow && !w.minimized) { w.minimized = true; ours.push(w); }
        });
        console.warn("guesthouse-steam-quiet: a game runs; minimized " + ours.length + " Steam window(s)");
    }
    function back() {
        var now = windows();
        console.warn("guesthouse-steam-quiet: the last game window closed; restoring " + ours.length);
        ours.forEach(function (w) { if (now.indexOf(w) >= 0) w.minimized = false; });
        ours = [];
    }
    Timer { id: later; interval: 1000 * Number(root.conf("delay", 20)); repeat: false; onTriggered: root.quiet() }
    Connections {
        target: Workspace
        function onWindowAdded(w) { if (root.isGame(w)) later.restart(); }
        function onWindowRemoved(w) { if (root.isGame(w) && root.games(w) === 0) { later.stop(); root.back(); } }
    }
    Component.onCompleted: if (games() > 0) later.restart()
}
