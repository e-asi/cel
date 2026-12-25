"use strict";
(() => {
    let introduced = false;
    const states = {
        broadcasting: { color: "#d694ff", core: "#ffffff", zh: "紫色 · 广播", en: "Violet · broadcasting" },
        waiting: { color: "#ffae42", core: "#fff7db", zh: "琥珀色 · 等待", en: "Amber · waiting" },
        idle: { color: "#e4ecff", core: "#ffffff", zh: "银灰色 · 空闲", en: "Silver · idle" },
        ready: { color: "#3ef4ff", core: "#ebffff", zh: "青色 · 就绪", en: "Aqua · ready" },
        running: { color: "#5eabff", core: "#eef6ff", zh: "蓝色 · 运行", en: "Blue · running" },
        done: { color: "#76f763", core: "#f4ffe0", zh: "绿色 · 完成", en: "Green · complete" }
    };
    // Fallback main-thread coordinates & draw routines (only used if OffscreenCanvas Worker is unavailable).
    const die = { x: 49.5, y: 69.0 };
    const hub = { x: 50.0, y: 33.0 };
    const orange = { x: 18.5, y: 19.0 };
    const silver = { x: 28.0, y: 32.5 };
    const cyan = { x: 19.5, y: 48.5 };
    const blue = { x: 79.5, y: 22.0 };
    const green = { x: 63.0, y: 54.0 };
    const orbList = [
        { pos: hub, color: states.broadcasting.color, r: 15, phase: 0.0 },
        { pos: orange, color: states.waiting.color, r: 11, phase: 0.9 },
        { pos: silver, color: states.idle.color, r: 9, phase: 1.8 },
        { pos: cyan, color: states.ready.color, r: 11, phase: 2.7 },
        { pos: blue, color: states.running.color, r: 12, phase: 3.6 },
        { pos: green, color: states.done.color, r: 12, phase: 4.5 }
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
        { p0: hub, p1: { x: 35, y: 23 }, p2: orange, color: states.waiting.color, core: states.waiting.core, delay: 0.12 },
        { p0: hub, p1: { x: 39, y: 32 }, p2: silver, color: states.idle.color, core: states.idle.core, delay: 0.16 },
        { p0: hub, p1: { x: 34, y: 43 }, p2: cyan, color: states.ready.color, core: states.ready.core, delay: 0.20 },
        { p0: hub, p1: { x: 65, y: 26 }, p2: blue, color: states.running.color, core: states.running.core, delay: 0.18 },
        { p0: hub, p1: { x: 58, y: 44 }, p2: green, color: states.done.color, core: states.done.core, delay: 0.23 }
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
    function drawFx(ctx, burstProgress, ambientSec) {
        const size = ctx.canvas.width;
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
            glow(ctx, hub.x, hub.y, 24, states.broadcasting.color, 0.85 * hubFlash);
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
    class CelSignal extends HTMLElement {
        img = document.createElement("img");
        canvas = document.createElement("canvas");
        ctx = null;
        worker = null;
        workerId = 0;
        transferred = false;
        frame = 0;
        link = null;
        observer = null;
        visible = true;
        burstStart = null;
        ambientOrigin = performance.now();
        lastDraw = 0;
        connectedCallback() {
            this.link = this.closest("a");
            if (this.link) {
                const lang = document.documentElement.lang.startsWith("zh") ? "zh" : "en";
                const legend = Object.values(states).map(state => state[lang]).join(lang === "zh" ? "，" : ", ");
                this.link.setAttribute("aria-description", legend);
            }
            const inHeader = Boolean(this.closest("header"));
            this.img.className = "cel-signal-art";
            this.img.src = "/cel-signal.webp";
            this.img.alt = "";
            this.img.decoding = "async";
            this.img.loading = inHeader ? "eager" : "lazy";
            // If this custom element was re-connected after transferControlToOffscreen, allocate a fresh canvas.
            if (this.transferred) {
                this.canvas = document.createElement("canvas");
                this.transferred = false;
            }
            this.canvas.className = "cel-signal-fx";
            const dpr = Math.min(2, Math.max(1.5, window.devicePixelRatio || 1));
            const size = Math.round(96 * dpr);
            this.replaceChildren(this.img, this.canvas);
            const initialBurst = !introduced && inHeader;
            if (initialBurst)
                introduced = true;
            const reducedMotion = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
            // Prefer running all continuous radial-gradient & comet-tail rendering on the dedicated background Worker thread.
            const hub = window.CelFx;
            if (hub && typeof this.canvas.transferControlToOffscreen === "function") {
                const worker = hub.acquire();
                if (worker) {
                    try {
                        const offscreen = this.canvas.transferControlToOffscreen();
                        this.transferred = true;
                        this.worker = worker;
                        this.workerId = hub.nextId();
                        worker.postMessage({
                            type: "init-signal",
                            id: this.workerId,
                            canvas: offscreen,
                            size,
                            burst: initialBurst,
                            reducedMotion
                        }, [offscreen]);
                    }
                    catch {
                        this.worker = null;
                        this.workerId = 0;
                    }
                }
            }
            if (!this.worker && !this.transferred) {
                this.canvas.width = this.canvas.height = size;
                this.ctx = this.canvas.getContext("2d");
                if (!this.ctx)
                    return;
                if (initialBurst && !reducedMotion) {
                    this.burstStart = performance.now();
                }
            }
            const target = this.link ?? this;
            target.addEventListener("pointerenter", this.triggerBurst, { passive: true });
            target.addEventListener("pointerdown", this.restartBurst, { passive: true });
            target.addEventListener("focus", this.triggerBurst);
            document.addEventListener("visibilitychange", this.onPolicyChange);
            if ("IntersectionObserver" in window) {
                this.observer = new IntersectionObserver(entries => {
                    this.visible = entries.some(entry => entry.isIntersecting);
                    this.syncLoop();
                }, { threshold: 0.05 });
                this.observer.observe(this);
            }
            this.syncLoop();
        }
        disconnectedCallback() {
            if (this.worker && this.workerId) {
                this.worker.postMessage({ type: "dispose", id: this.workerId });
                this.worker = null;
                this.workerId = 0;
            }
            this.stopLoop();
            this.observer?.disconnect();
            this.observer = null;
            const target = this.link ?? this;
            target.removeEventListener("pointerenter", this.triggerBurst);
            target.removeEventListener("pointerdown", this.restartBurst);
            target.removeEventListener("focus", this.triggerBurst);
            document.removeEventListener("visibilitychange", this.onPolicyChange);
        }
        stopLoop() {
            if (this.frame) {
                cancelAnimationFrame(this.frame);
                this.frame = 0;
            }
        }
        onPolicyChange = () => {
            this.syncLoop();
        };
        triggerBurst = () => {
            if (this.worker && this.workerId) {
                this.worker.postMessage({ type: "signal-burst", id: this.workerId, restart: false });
                return;
            }
            if (!this.ctx || this.burstStart !== null)
                return;
            this.burstStart = performance.now();
            this.syncLoop();
        };
        restartBurst = () => {
            if (this.worker && this.workerId) {
                this.worker.postMessage({ type: "signal-burst", id: this.workerId, restart: true });
                return;
            }
            if (!this.ctx)
                return;
            this.burstStart = performance.now();
            if (!this.frame) {
                this.frame = requestAnimationFrame(this.tick);
            }
        };
        syncLoop() {
            if (this.worker && this.workerId) {
                this.worker.postMessage({
                    type: "signal-state",
                    id: this.workerId,
                    visible: this.visible,
                    hidden: document.hidden
                });
                return;
            }
            if (!this.ctx)
                return;
            if (document.hidden || !this.visible) {
                this.stopLoop();
                return;
            }
            if (!this.frame) {
                this.frame = requestAnimationFrame(this.tick);
            }
        }
        tick = (now) => {
            this.frame = 0;
            const ctx = this.ctx;
            if (!ctx || document.hidden || !this.visible)
                return;
            let burstProgress = 1;
            if (this.burstStart !== null) {
                burstProgress = ramp(now - this.burstStart, 0, burstDuration);
                if (burstProgress >= 1) {
                    this.burstStart = null;
                }
            }
            if (this.burstStart === null && now - this.lastDraw < 32) {
                this.frame = requestAnimationFrame(this.tick);
                return;
            }
            this.lastDraw = now;
            const ambientSec = (now - this.ambientOrigin) / 1000;
            drawFx(ctx, burstProgress, ambientSec);
            this.frame = requestAnimationFrame(this.tick);
        };
    }
    customElements.define("cel-signal", CelSignal);
})();
