"use strict";
(() => {
    "use strict";
    const workerScope = self;
    const scheduleFrame = typeof requestAnimationFrame === "function"
        ? (cb) => requestAnimationFrame(cb)
        : (cb) => setTimeout(() => cb(performance.now()), 16);
    const cancelScheduledFrame = typeof cancelAnimationFrame === "function"
        ? (handle) => cancelAnimationFrame(handle)
        : (handle) => clearTimeout(handle);
    // ============================================================================
    // 1. <cel-signal> Offscreen Dynamic Light-Ball & Burst Renderer
    // ============================================================================
    const die = { x: 49.5, y: 69.0 };
    const hub = { x: 50.0, y: 33.0 };
    const orange = { x: 18.5, y: 19.0 };
    const silver = { x: 28.0, y: 32.5 };
    const cyan = { x: 19.5, y: 48.5 };
    const blue = { x: 79.5, y: 22.0 };
    const green = { x: 63.0, y: 54.0 };
    const orbList = [
        { pos: hub, color: "#d694ff", r: 15, phase: 0.0 },
        { pos: orange, color: "#ffae42", r: 11, phase: 0.9 },
        { pos: silver, color: "#e4ecff", r: 9, phase: 1.8 },
        { pos: cyan, color: "#3ef4ff", r: 11, phase: 2.7 },
        { pos: blue, color: "#5eabff", r: 12, phase: 3.6 },
        { pos: green, color: "#76f763", r: 12, phase: 4.5 }
    ];
    const ambientPaths = [
        { p0: orange, p1: { x: 49, y: 10 }, p2: blue, color: "#d494ff", core: "#ffffff", speed: 0.52, offset: 0.00 },
        { p0: orange, p1: { x: 15, y: 44 }, p2: green, color: "#ffad3b", core: "#fff6d6", speed: 0.46, offset: 0.28 },
        { p0: cyan, p1: { x: 54, y: 52 }, p2: blue, color: "#3cf4ff", core: "#ebffff", speed: 0.56, offset: 0.54 },
        { p0: blue, p1: { x: 81, y: 45 }, p2: green, color: "#76f763", core: "#f4ffe0", speed: 0.60, offset: 0.78 },
        { p0: die, p1: { x: 33, y: 63 }, p2: { x: 20, y: 71 }, color: "#ffca4f", core: "#fff8db", speed: 0.64, offset: 0.16 },
        { p0: die, p1: { x: 71, y: 70 }, p2: { x: 44, y: 79 }, color: "#42f6ff", core: "#ebffff", speed: 0.64, offset: 0.66 }
    ];
    const burstSpokes = [
        { p0: hub, p1: { x: 35, y: 23 }, p2: orange, color: "#ffae42", core: "#fff7db", delay: 0.12 },
        { p0: hub, p1: { x: 39, y: 32 }, p2: silver, color: "#e4ecff", core: "#ffffff", delay: 0.16 },
        { p0: hub, p1: { x: 34, y: 43 }, p2: cyan, color: "#3ef4ff", core: "#ebffff", delay: 0.20 },
        { p0: hub, p1: { x: 65, y: 26 }, p2: blue, color: "#5eabff", core: "#eef6ff", delay: 0.18 },
        { p0: hub, p1: { x: 58, y: 44 }, p2: green, color: "#76f763", core: "#f4ffe0", delay: 0.23 }
    ];
    const sparkles = [
        { x: 32, y: 15, r: 1.4, phase: 0.3, speed: 2.3, color: "#ffe2b0" },
        { x: 67, y: 13, r: 1.4, phase: 1.5, speed: 2.0, color: "#bfe4ff" },
        { x: 78, y: 42, r: 1.4, phase: 2.7, speed: 2.5, color: "#a6ffbc" },
        { x: 36, y: 47, r: 1.3, phase: 3.9, speed: 2.1, color: "#b6f7ff" },
        { x: 61, y: 27, r: 1.3, phase: 5.0, speed: 2.4, color: "#f0ccff" }
    ];
    const burstDuration = 1500;
    function ramp(v, start, end) {
        return Math.min(1, Math.max(0, (v - start) / (end - start)));
    }
    function quadAt(p0, p1, p2, t) {
        const u = 1 - t;
        return {
            x: u * u * p0.x + 2 * u * t * p1.x + t * t * p2.x,
            y: u * u * p0.y + 2 * u * t * p1.y + t * t * p2.y
        };
    }
    function glow(ctx, x, y, r, color, alpha) {
        if (alpha <= 0.008)
            return;
        const g = ctx.createRadialGradient(x, y, 0, x, y, r);
        g.addColorStop(0, "#ffffff");
        g.addColorStop(0.32, color);
        g.addColorStop(1, color + "00");
        ctx.save();
        ctx.globalCompositeOperation = "lighter";
        ctx.globalAlpha = alpha;
        ctx.fillStyle = g;
        ctx.fillRect(x - r, y - r, r * 2, r * 2);
        ctx.restore();
    }
    function drawSignalBall(ctx, p0, p1, p2, t, color, core, radius, tailLen, alpha = 1) {
        if (t <= 0 || t >= 1 || alpha <= 0.01)
            return;
        const fade = Math.min(1, t * 8, (1 - t) * 8) * alpha;
        if (fade <= 0.01)
            return;
        const steps = 8;
        ctx.save();
        ctx.lineCap = "round";
        ctx.globalCompositeOperation = "lighter";
        for (let i = 0; i < steps; i++) {
            const f0 = i / steps;
            const f1 = (i + 1) / steps;
            const t0 = Math.max(0, t - f0 * tailLen);
            const t1 = Math.max(0, t - f1 * tailLen);
            if (t0 <= t1)
                continue;
            const a0 = quadAt(p0, p1, p2, t0);
            const a1 = quadAt(p0, p1, p2, t1);
            ctx.strokeStyle = color;
            ctx.globalAlpha = (1 - f0) * 0.85 * fade;
            ctx.lineWidth = Math.max(1.0, radius * 1.15 * (1 - f0 * 0.72));
            ctx.beginPath();
            ctx.moveTo(a0.x, a0.y);
            ctx.lineTo(a1.x, a1.y);
            ctx.stroke();
        }
        ctx.restore();
        const head = quadAt(p0, p1, p2, t);
        glow(ctx, head.x, head.y, radius * 3.1, color, 0.9 * fade);
        ctx.save();
        ctx.globalAlpha = 0.55 * fade;
        ctx.fillStyle = "#120a24";
        ctx.beginPath();
        ctx.arc(head.x, head.y, radius * 1.18, 0, Math.PI * 2);
        ctx.fill();
        ctx.globalAlpha = fade;
        ctx.fillStyle = color;
        ctx.beginPath();
        ctx.arc(head.x, head.y, radius, 0, Math.PI * 2);
        ctx.fill();
        ctx.fillStyle = core;
        ctx.beginPath();
        ctx.arc(head.x - radius * 0.18, head.y - radius * 0.18, radius * 0.58, 0, Math.PI * 2);
        ctx.fill();
        ctx.restore();
    }
    function drawSignalFx(ctx, size, burstProgress, ambientSec) {
        const scale = size / 100;
        ctx.setTransform(scale, 0, 0, scale, 0, 0);
        ctx.clearRect(0, 0, 100, 100);
        const breath = 0.5 + 0.5 * Math.sin(ambientSec * 2.0);
        const burstActive = burstProgress < 1;
        const dieFlash = burstActive ? Math.sin(Math.PI * ramp(burstProgress, 0, 0.35)) : 0;
        glow(ctx, die.x, die.y, 16 + 8 * dieFlash, "#7ef6ff", 0.18 + 0.14 * breath + 0.55 * dieFlash);
        for (const orb of orbList) {
            const b = 0.5 + 0.5 * Math.sin(ambientSec * 1.8 + orb.phase);
            glow(ctx, orb.pos.x, orb.pos.y, orb.r, orb.color, 0.08 + 0.10 * b);
        }
        for (const path of ambientPaths) {
            const cycle = (ambientSec * path.speed + path.offset) % 1;
            drawSignalBall(ctx, path.p0, path.p1, path.p2, cycle, path.color, path.core, 3.3, 0.28, 0.95);
        }
        if (burstActive) {
            const upT = ramp(burstProgress, 0.0, 0.24);
            if (upT > 0 && upT < 1) {
                drawSignalBall(ctx, die, { x: 50, y: 51 }, hub, upT, "#7ef6ff", "#ffffff", 4.4, 0.34, 1);
            }
            const ringT = ramp(burstProgress, 0.0, 0.48);
            if (ringT > 0 && ringT < 1) {
                const ease = 1 - (1 - ringT) ** 2;
                ctx.save();
                ctx.globalCompositeOperation = "lighter";
                ctx.globalAlpha = (1 - ringT) * 0.85;
                ctx.strokeStyle = "#9ef8ff";
                ctx.lineWidth = 2.6 * (1 - ringT * 0.45);
                ctx.beginPath();
                ctx.ellipse(die.x, die.y - ease * 18, 6 + ease * 36, 3 + ease * 16, 0, 0, Math.PI * 2);
                ctx.stroke();
                ctx.restore();
            }
            const hubFlash = Math.sin(Math.PI * ramp(burstProgress, 0.15, 0.42));
            glow(ctx, hub.x, hub.y, 24, "#d694ff", 0.85 * hubFlash);
            for (const spoke of burstSpokes) {
                const t = ramp(burstProgress, spoke.delay, spoke.delay + 0.34);
                if (t > 0 && t < 1) {
                    drawSignalBall(ctx, spoke.p0, spoke.p1, spoke.p2, t, spoke.color, spoke.core, 4.2, 0.32, 1);
                }
                const arrive = Math.sin(Math.PI * ramp(burstProgress, spoke.delay + 0.28, spoke.delay + 0.54));
                if (arrive > 0.01) {
                    glow(ctx, spoke.p2.x, spoke.p2.y, 18, spoke.color, 0.88 * arrive);
                }
            }
            const relayT = ramp(burstProgress, 0.44, 0.96);
            if (relayT > 0 && relayT < 1) {
                drawSignalBall(ctx, orange, { x: 49, y: 10 }, blue, relayT, "#ffbe4d", "#ffffff", 4.0, 0.34, 1);
                drawSignalBall(ctx, cyan, { x: 54, y: 52 }, blue, relayT, "#3cf8ff", "#ffffff", 4.0, 0.34, 1);
                drawSignalBall(ctx, blue, { x: 81, y: 45 }, green, relayT, "#7cf868", "#ffffff", 4.0, 0.34, 1);
                drawSignalBall(ctx, die, { x: 33, y: 63 }, { x: 20, y: 71 }, relayT, "#ffd04d", "#ffffff", 3.6, 0.30, 1);
                drawSignalBall(ctx, die, { x: 71, y: 70 }, { x: 44, y: 79 }, relayT, "#44f8ff", "#ffffff", 3.6, 0.30, 1);
            }
        }
        ctx.save();
        ctx.globalCompositeOperation = "lighter";
        for (const s of sparkles) {
            const tw = 0.5 + 0.5 * Math.sin(ambientSec * s.speed + s.phase);
            if (tw < 0.35)
                continue;
            const alpha = ((tw - 0.35) / 0.65) * (burstActive ? 0.95 : 0.78);
            const sx = s.x;
            const sy = s.y + Math.sin(ambientSec * 0.9 + s.phase) * 0.6;
            ctx.globalAlpha = alpha;
            ctx.fillStyle = s.color;
            ctx.beginPath();
            ctx.arc(sx, sy, s.r, 0, Math.PI * 2);
            ctx.fill();
            const arm = s.r * 2.6 * tw;
            ctx.strokeStyle = "#ffffff";
            ctx.lineWidth = 0.7;
            ctx.beginPath();
            ctx.moveTo(sx - arm, sy);
            ctx.lineTo(sx + arm, sy);
            ctx.moveTo(sx, sy - arm);
            ctx.lineTo(sx, sy + arm);
            ctx.stroke();
        }
        ctx.restore();
    }
    // ============================================================================
    // 2. Homepage Hero 3D Isometric Actor Message Map Renderer (Cached Base Layer)
    // ============================================================================
    const mapNodes = [
        { x: -1.85, y: 1.35, h: 21, w: 0.71, name: "client", label: [-37, 23] },
        { x: -0.25, y: -0.60, h: 53, w: 0.94, name: "scheduler", label: [-41, -8] },
        { x: 1.70, y: -1.80, h: 22, w: 0.70, name: "worker_a", label: [-25, -9] },
        { x: 2.03, y: 1.00, h: 28, w: 0.72, name: "worker_b", label: [11, 19] }
    ];
    const sortedMapNodes = [...mapNodes].sort((a, b) => a.x + a.y - b.x - b.y);
    const mapPaths = [
        [[-1.85, 1.35], [-1.85, -0.60], [-0.25, -0.60]],
        [[-0.25, -0.60], [-0.25, -1.80], [1.70, -1.80]],
        [[-0.25, -0.60], [2.03, -0.60], [2.03, 1.00]]
    ];
    const projectIso = (x, y, z = 0) => [
        266 + 51 * (x - y),
        188 + 25 * (x + y) - z
    ];
    const projectedPaths = mapPaths.map(path => path.map(p => projectIso(p[0], p[1], 2)));
    function strokeLine(ct, points, color, width = 1) {
        ct.beginPath();
        points.forEach(([x, y], i) => (i ? ct.lineTo(x, y) : ct.moveTo(x, y)));
        ct.strokeStyle = color;
        ct.lineWidth = width;
        ct.stroke();
    }
    function fillFace(ct, points, fill, stroke) {
        ct.beginPath();
        points.forEach(([x, y], i) => (i ? ct.lineTo(x, y) : ct.moveTo(x, y)));
        ct.closePath();
        ct.fillStyle = fill;
        ct.fill();
        if (stroke) {
            ct.strokeStyle = stroke;
            ct.lineWidth = 1;
            ct.stroke();
        }
    }
    function isoSquare(x, y, w, z) {
        return [[-1, -1], [1, -1], [1, 1], [-1, 1]].map(([dx, dy]) => projectIso(x + (dx * w) / 2, y + (dy * w) / 2, z));
    }
    function isoBlock(ct, x, y, w, h, base, palette) {
        const upper = isoSquare(x, y, w, base + h);
        const lower = isoSquare(x, y, w, base);
        fillFace(ct, [upper[1], upper[2], lower[2], lower[1]], palette[1], palette[3]);
        fillFace(ct, [upper[2], upper[3], lower[3], lower[2]], palette[2], palette[3]);
        fillFace(ct, upper, palette[0], palette[3]);
    }
    function bakeMapBackground(width, height) {
        if (width <= 0 || height <= 0)
            return null;
        const layer = new OffscreenCanvas(width, height);
        const ct = layer.getContext("2d");
        if (!ct)
            return null;
        ct.setTransform(width / 545, 0, 0, height / 337, 0, 0);
        ct.clearRect(0, 0, 545, 337);
        for (let i = -12; i <= 12; i += 0.5) {
            const color = Number.isInteger(i) ? "#7499e02a" : "#7499e010";
            strokeLine(ct, [projectIso(i, -12), projectIso(i, 12)], color, 0.8);
            strokeLine(ct, [projectIso(-12, i), projectIso(12, i)], color, 0.8);
        }
        for (const pts of projectedPaths) {
            strokeLine(ct, pts, "#285877", 3.8);
            ct.setLineDash([4, 4]);
            strokeLine(ct, pts, "#7fe8ff", 1.5);
            ct.setLineDash([]);
        }
        return layer;
    }
    function bakeMapForeground(width, height) {
        if (width <= 0 || height <= 0)
            return null;
        const layer = new OffscreenCanvas(width, height);
        const ct = layer.getContext("2d");
        if (!ct)
            return null;
        ct.setTransform(width / 545, 0, 0, height / 337, 0, 0);
        ct.clearRect(0, 0, 545, 337);
        for (const n of sortedMapNodes) {
            const isHot = n.name === "scheduler";
            const palette = isHot
                ? ["#a189ff", "#3c2d70", "#5949a0", "#a28aff"]
                : ["#5cbedc", "#153e60", "#245e83", "#74d5ff"];
            const depth = isHot ? 4 : 3;
            isoBlock(ct, n.x, n.y, n.w * 1.27, 4, 0, ["#254468", "#162b4a", "#1c385d", "#577ba3"]);
            for (let j = 0; j < depth; j++) {
                isoBlock(ct, n.x, n.y, n.w, n.h / depth - 2, 6 + (j * n.h) / depth, palette);
            }
            const z = 6 + n.h;
            const top = isoSquare(n.x, n.y, n.w * 0.71, z);
            fillFace(ct, top, isHot ? "#c4b5fd" : "#9beeff", isHot ? "#e2d7ff" : "#c6f9ff");
            for (let i = 0; i < 4; i++) {
                const x = n.x - n.w * 0.20 + i * n.w * 0.13;
                strokeLine(ct, [projectIso(x, n.y - n.w * 0.19, z + 1), projectIso(x, n.y + n.w * 0.13, z + 1)], isHot ? "#6250a2" : "#2586a6", 1.35);
            }
            const [lx, ly] = projectIso(n.x, n.y, isHot ? n.h + 28 : n.h + 19);
            const tx = lx + n.label[0];
            const ty = ly + n.label[1];
            ct.font = "11px Consolas, monospace";
            const labelWidth = ct.measureText(n.name).width;
            const labelY = n.name === "client" || n.name === "worker_b"
                ? projectIso(n.x, n.y)[1] + n.label[1] + 6
                : ty;
            ct.fillStyle = "#0b1427ed";
            ct.fillRect(tx - 5, labelY - 11, labelWidth + 10, 16);
            ct.fillStyle = isHot ? "#d8caff" : "#d7f4ff";
            ct.fillText(n.name, tx, labelY + 1);
        }
        return layer;
    }
    const signals = new Map();
    const maps = new Map();
    let loopHandle = 0;
    function drawMapFrame(surface, now) {
        const { ctx, width, height } = surface;
        if (width <= 0 || height <= 0)
            return;
        if (surface.canvas.width !== width || surface.canvas.height !== height) {
            surface.canvas.width = width;
            surface.canvas.height = height;
        }
        if (!surface.bgLayer || surface.bgLayer.width !== width || surface.bgLayer.height !== height) {
            surface.bgLayer = bakeMapBackground(width, height);
            surface.fgLayer = bakeMapForeground(width, height);
        }
        ctx.setTransform(1, 0, 0, 1, 0, 0);
        ctx.clearRect(0, 0, width, height);
        if (surface.bgLayer)
            ctx.drawImage(surface.bgLayer, 0, 0);
        const inMotion = surface.started > 0 && now >= surface.started;
        const progress = inMotion ? Math.min((now - surface.started) / 1450, 1) : -0.1;
        if (inMotion) {
            ctx.save();
            ctx.setTransform(width / 545, 0, 0, height / 337, 0, 0);
            projectedPaths.forEach((pts, i) => {
                const position = i === 0 ? progress * 2 : (progress - 0.5) * 2;
                const p = Math.min(1, Math.max(0, position));
                if (position > 0 && position < 1) {
                    const segment = p < 0.5 ? 0 : 1;
                    const f = (p * 2) % 1;
                    const a = pts[segment];
                    const b = pts[segment + 1];
                    const px = a[0] + (b[0] - a[0]) * f;
                    const py = a[1] + (b[1] - a[1]) * f;
                    glow(ctx, px, py, 16, "#70dfff", 0.72);
                    fillFace(ctx, [[px, py - 4], [px + 7, py], [px, py + 4], [px - 7, py]], "#d8fbff");
                }
            });
            ctx.restore();
        }
        if (surface.fgLayer)
            ctx.drawImage(surface.fgLayer, 0, 0);
        if (inMotion && progress >= 1) {
            surface.started = 0;
            workerScope.postMessage({ type: "map-delivered", id: surface.id });
        }
    }
    function needsLoop() {
        for (const sig of signals.values()) {
            if (sig.visible && !sig.hidden && (!sig.reducedMotion || sig.burstStart !== null))
                return true;
        }
        for (const mp of maps.values()) {
            if (mp.visible && !mp.hidden && mp.started > 0)
                return true;
        }
        return false;
    }
    function ensureLoop() {
        if (!loopHandle && needsLoop()) {
            loopHandle = scheduleFrame(tick);
        }
    }
    function tick(now) {
        loopHandle = 0;
        for (const sig of signals.values()) {
            if (!sig.visible || sig.hidden)
                continue;
            let burstProgress = 1;
            if (sig.burstStart !== null) {
                burstProgress = ramp(now - sig.burstStart, 0, burstDuration);
                if (burstProgress >= 1)
                    sig.burstStart = null;
            }
            else if (sig.reducedMotion) {
                continue;
            }
            if (sig.burstStart === null && now - sig.lastDraw < 32)
                continue;
            sig.lastDraw = now;
            const ambientSec = (now - sig.ambientOrigin) / 1000;
            drawSignalFx(sig.ctx, sig.size, burstProgress, ambientSec);
        }
        for (const mp of maps.values()) {
            if (!mp.visible || mp.hidden || mp.started <= 0)
                continue;
            drawMapFrame(mp, now);
        }
        if (needsLoop()) {
            loopHandle = scheduleFrame(tick);
        }
    }
    workerScope.onmessage = (event) => {
        const msg = event.data;
        switch (msg.type) {
            case "init-signal": {
                const ctx = msg.canvas.getContext("2d");
                if (!ctx)
                    return;
                msg.canvas.width = msg.canvas.height = msg.size;
                const now = performance.now();
                const surface = {
                    kind: "signal",
                    id: msg.id,
                    canvas: msg.canvas,
                    ctx,
                    size: msg.size,
                    visible: true,
                    hidden: false,
                    reducedMotion: msg.reducedMotion,
                    burstStart: msg.burst && !msg.reducedMotion ? now : null,
                    ambientOrigin: now,
                    lastDraw: 0
                };
                signals.set(msg.id, surface);
                drawSignalFx(ctx, msg.size, surface.burstStart !== null ? 0 : 1, 0);
                ensureLoop();
                break;
            }
            case "signal-state": {
                const sig = signals.get(msg.id);
                if (!sig)
                    return;
                sig.visible = msg.visible;
                sig.hidden = msg.hidden;
                ensureLoop();
                break;
            }
            case "signal-burst": {
                const sig = signals.get(msg.id);
                if (!sig || sig.reducedMotion)
                    return;
                if (!msg.restart && sig.burstStart !== null)
                    return;
                sig.burstStart = performance.now();
                ensureLoop();
                break;
            }
            case "init-map": {
                const ctx = msg.canvas.getContext("2d");
                if (!ctx)
                    return;
                const now = performance.now();
                const surface = {
                    kind: "map",
                    id: msg.id,
                    canvas: msg.canvas,
                    ctx,
                    width: msg.width,
                    height: msg.height,
                    bgLayer: null,
                    fgLayer: null,
                    visible: true,
                    hidden: false,
                    started: msg.sendNow && !msg.reducedMotion ? now : 0
                };
                maps.set(msg.id, surface);
                drawMapFrame(surface, now);
                if (msg.sendNow && msg.reducedMotion) {
                    workerScope.postMessage({ type: "map-delivered", id: msg.id });
                }
                ensureLoop();
                break;
            }
            case "map-resize": {
                const mp = maps.get(msg.id);
                if (!mp)
                    return;
                if (mp.width === msg.width && mp.height === msg.height)
                    return;
                mp.width = msg.width;
                mp.height = msg.height;
                mp.bgLayer = null;
                mp.fgLayer = null;
                drawMapFrame(mp, performance.now());
                break;
            }
            case "map-state": {
                const mp = maps.get(msg.id);
                if (!mp)
                    return;
                mp.visible = msg.visible;
                mp.hidden = msg.hidden;
                ensureLoop();
                break;
            }
            case "map-send": {
                const mp = maps.get(msg.id);
                if (!mp)
                    return;
                if (msg.reducedMotion) {
                    mp.started = 0;
                    drawMapFrame(mp, performance.now());
                    workerScope.postMessage({ type: "map-delivered", id: msg.id });
                    return;
                }
                mp.started = performance.now();
                ensureLoop();
                break;
            }
            case "dispose": {
                signals.delete(msg.id);
                maps.delete(msg.id);
                if (!needsLoop() && loopHandle) {
                    cancelScheduledFrame(loopHandle);
                    loopHandle = 0;
                }
                break;
            }
        }
    };
})();
