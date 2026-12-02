/* SoliDB Landing Hero — Immersive 3D Multi-Model Engine Backdrop
   Renders a unified, depth-layered 3D spatial scene uniting:
     • Graph constellation with live multi-hop traversal pulses
     • Floating translucent JSON document shards linked across models
     • Continuous multi-ribbon time-series waveforms with bucket columns
     • Integrated ambient geometry for Vectors, Columnar, Search & Geo
   Responds to 3D mouse parallax, scroll depth, model-list hover spotlight,
   slideshow changes, theme switches (dark/light), and prefers-reduced-motion. */
(function () {
  "use strict";

  var container = document.querySelector("[data-hero-bg]");
  if (!container) return;

  var canvas = container.querySelector("[data-hero-canvas]");
  if (!canvas || !canvas.getContext) return;
  var ctx = canvas.getContext("2d");
  if (!ctx) return;

  var hero = container.closest(".hero") || container.parentElement;
  var reduceMotion = window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)").matches;

  // ---------------------------------------------------------------------------
  // Deterministic PRNG so the spatial composition is balanced on every load
  // ---------------------------------------------------------------------------
  function mulberry32(seed) {
    return function () {
      seed |= 0;
      seed = (seed + 0x6d2b79f5) | 0;
      var t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
      t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
      return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
    };
  }
  var rand = mulberry32(0x5011db);

  // ---------------------------------------------------------------------------
  // Theme palette extraction (live-updated on data-theme changes)
  // ---------------------------------------------------------------------------
  function parseColor(str, fallback) {
    if (!str) return fallback;
    str = str.trim();
    if (str.charAt(0) === "#") {
      var hex = str.slice(1);
      if (hex.length === 3) {
        hex = hex[0] + hex[0] + hex[1] + hex[1] + hex[2] + hex[2];
      }
      if (hex.length === 6) {
        return [
          parseInt(hex.slice(0, 2), 16),
          parseInt(hex.slice(2, 4), 16),
          parseInt(hex.slice(4, 6), 16)
        ];
      }
    }
    var m = str.match(/rgba?\((\d+)[,\s]+(\d+)[,\s]+(\d+)/);
    if (m) return [+m[1], +m[2], +m[3]];
    return fallback;
  }

  function rgba(rgb, a) {
    if (a <= 0.001) return "rgba(0,0,0,0)";
    return "rgba(" + rgb[0] + "," + rgb[1] + "," + rgb[2] + "," + (a > 1 ? 1 : a).toFixed(3) + ")";
  }

  var theme = {
    isLight: false,
    accent: [234, 123, 59],
    accentBright: [245, 148, 87],
    data: [92, 180, 246],
    str: [127, 212, 168],
    text: [242, 244, 248],
    text2: [162, 170, 184],
    text3: [109, 118, 136],
    rule: [44, 51, 66],
    surface: [17, 20, 26],
    bg: [10, 11, 14]
  };

  function readTheme() {
    var root = document.documentElement;
    var cs = getComputedStyle(root);
    theme.isLight = root.getAttribute("data-theme") === "light";
    theme.accent = parseColor(cs.getPropertyValue("--accent"), theme.isLight ? [198, 80, 18] : [234, 123, 59]);
    theme.accentBright = parseColor(cs.getPropertyValue("--accent-bright"), theme.isLight ? [173, 68, 13] : [245, 148, 87]);
    theme.data = parseColor(cs.getPropertyValue("--data"), theme.isLight ? [3, 105, 161] : [92, 180, 246]);
    theme.str = parseColor(cs.getPropertyValue("--code-str"), theme.isLight ? [21, 115, 71] : [127, 212, 168]);
    theme.text = parseColor(cs.getPropertyValue("--text"), theme.isLight ? [14, 17, 22] : [242, 244, 248]);
    theme.text2 = parseColor(cs.getPropertyValue("--text-2"), theme.isLight ? [67, 75, 92] : [162, 170, 184]);
    theme.text3 = parseColor(cs.getPropertyValue("--text-3"), theme.isLight ? [102, 112, 133] : [109, 118, 136]);
    theme.rule = parseColor(cs.getPropertyValue("--rule-strong"), theme.isLight ? [188, 196, 214] : [44, 51, 66]);
    theme.surface = parseColor(cs.getPropertyValue("--surface"), theme.isLight ? [255, 255, 255] : [17, 20, 26]);
    theme.bg = parseColor(cs.getPropertyValue("--bg"), theme.isLight ? [250, 250, 250] : [10, 11, 14]);
  }
  readTheme();

  if (typeof MutationObserver !== "undefined") {
    new MutationObserver(function () {
      readTheme();
      if (reduceMotion) renderFrame(0);
    }).observe(document.documentElement, { attributes: true, attributeFilter: ["data-theme"] });
  }

  // ---------------------------------------------------------------------------
  // Canvas sizing (HiDPI capped at 2x)
  // ---------------------------------------------------------------------------
  var width = 1280;
  var height = 760;
  var dpr = 1;

  function resize() {
    var rect = container.getBoundingClientRect();
    width = Math.max(320, rect.width || window.innerWidth);
    height = Math.max(480, rect.height || 720);
    dpr = Math.min(window.devicePixelRatio || 1, 2);
    canvas.width = Math.round(width * dpr);
    canvas.height = Math.round(height * dpr);
    canvas.style.width = width + "px";
    canvas.style.height = height + "px";
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  }
  resize();

  // ---------------------------------------------------------------------------
  // Interactive camera, parallax & model focus weights
  // ---------------------------------------------------------------------------
  var pointer = { tx: 0, ty: 0, x: 0, y: 0, sx: -9999, sy: -9999, active: false };
  var scrollShift = { target: 0, current: 0 };
  var activeFocus = null;
  var slideHint = null;

  var MODEL_KEYS = ["graphs", "documents", "timeseries", "vectors", "columnar", "search", "geo"];
  var REST_WEIGHTS = {
    graphs: 0.96,
    documents: 0.94,
    timeseries: 1.0,
    vectors: 0.44,
    columnar: 0.44,
    search: 0.38,
    geo: 0.46
  };
  var weights = {};
  for (var wi = 0; wi < MODEL_KEYS.length; wi++) {
    weights[MODEL_KEYS[wi]] = REST_WEIGHTS[MODEL_KEYS[wi]];
  }

  function setFocus(model) {
    activeFocus = model || null;
    if (activeFocus) {
      container.setAttribute("data-focus", activeFocus);
    } else {
      container.removeAttribute("data-focus");
    }
    if (reduceMotion) {
      updateWeights(1);
      renderFrame(0);
    }
  }

  // Expose lightweight bridge for hero scripts (models hover + slideshow hint)
  window.__solidbHero = {
    setFocus: setFocus,
    setSlideHint: function (hint) { slideHint = hint || null; }
  };

  // Interactive specular spotlight + subtle 3D tilt on the capture workbench
  var captureCard = hero ? hero.querySelector(".capture") : null;

  function attachSpotlight(el, withTilt) {
    if (!el || reduceMotion) return;
    el.addEventListener("pointermove", function (e) {
      var r = el.getBoundingClientRect();
      if (!r.width || !r.height) return;
      var lx = e.clientX - r.left;
      var ly = e.clientY - r.top;
      el.style.setProperty("--spot-x", lx.toFixed(1) + "px");
      el.style.setProperty("--spot-y", ly.toFixed(1) + "px");
      el.style.setProperty("--spot-a", "1");
      if (withTilt) {
        // Keep text rock-steady when hovering directly inside <pre> to read or select
        var overCode = e.target && e.target.closest && e.target.closest("pre");
        if (overCode) {
          el.style.setProperty("--tilt-x", "0deg");
          el.style.setProperty("--tilt-y", "0deg");
        } else {
          var rx = ((ly / r.height) - 0.5) * -2.6;
          var ry = ((lx / r.width) - 0.5) * 2.6;
          el.style.setProperty("--tilt-x", rx.toFixed(2) + "deg");
          el.style.setProperty("--tilt-y", ry.toFixed(2) + "deg");
        }
      }
    }, { passive: true });
    el.addEventListener("pointerleave", function () {
      el.style.setProperty("--spot-a", "0");
      if (withTilt) {
        el.style.setProperty("--tilt-x", "0deg");
        el.style.setProperty("--tilt-y", "0deg");
      }
    }, { passive: true });
  }
  attachSpotlight(captureCard, true);

  if (hero) {
    hero.addEventListener("pointermove", function (e) {
      var rect = container.getBoundingClientRect();
      if (!rect.width || !rect.height) return;
      var nx = (e.clientX - rect.left) / rect.width;
      var ny = (e.clientY - rect.top) / rect.height;
      pointer.tx = (nx - 0.5) * 2;
      pointer.ty = (ny - 0.5) * 2;
      pointer.sx = e.clientX - rect.left;
      pointer.sy = e.clientY - rect.top;
      pointer.active = true;
    }, { passive: true });

    hero.addEventListener("pointerleave", function () {
      pointer.tx = 0;
      pointer.ty = 0;
      pointer.active = false;
    }, { passive: true });
  }

  function updateScroll() {
    if (!hero) return;
    var rect = hero.getBoundingClientRect();
    var progress = Math.max(-0.5, Math.min(1.5, -rect.top / Math.max(height, 1)));
    scrollShift.target = progress;
  }
  window.addEventListener("scroll", updateScroll, { passive: true });

  // ---------------------------------------------------------------------------
  // 3D perspective camera projection
  // ---------------------------------------------------------------------------
  var cam = { x: 0, y: 0, z: 0 };

  function project(x, y, z) {
    var dz = z - cam.z;
    if (dz < 0.18) dz = 0.18;
    var fov = Math.min(width, height * 1.45) * 0.92;
    var scale = fov / dz;
    var sx = width * 0.5 + (x - cam.x) * scale;
    var sy = height * 0.49 + (y - cam.y) * scale;
    var depthFade = Math.max(0.08, Math.min(1, 1.55 / (dz + 0.35)));
    return { x: sx, y: sy, s: scale / 600, fade: depthFade, z: dz };
  }

  // ---------------------------------------------------------------------------
  // Scene Entities: Ambient Dust Motes
  // ---------------------------------------------------------------------------
  var dust = [];
  for (var di = 0; di < 58; di++) {
    dust.push({
      x: (rand() - 0.5) * 3.0,
      y: (rand() - 0.5) * 1.85,
      z: 0.45 + rand() * 2.1,
      vx: (rand() - 0.5) * 0.012,
      vy: -0.004 - rand() * 0.01,
      r: 0.9 + rand() * 1.8,
      tone: rand() < 0.42 ? "accent" : (rand() < 0.78 ? "data" : "muted"),
      phase: rand() * Math.PI * 2
    });
  }

  // ---------------------------------------------------------------------------
  // Scene Entities: 3D Graph Constellation + Multi-Hop Traversal Pulses
  // ---------------------------------------------------------------------------
  var graphLabels = [
    "users/42", "orders/91a", "edge:follows", "nodes/eu-1",
    "orgs/acme", "edge:owns", "graph:hop2", "items/7f",
    "sessions/k9", "edge:bought", "cluster/n2", "users/ana"
  ];
  var graphNodes = [];
  var NODE_COUNT = 44;

  for (var gi = 0; gi < NODE_COUNT; gi++) {
    // Distribute in an enveloping 3D constellation with rich presence in upper-left,
    // top-canopy, flanks, and deep center behind the hero cards.
    var gx, gy, gz;
    if (gi < 14) {
      // Upper-left primary graph cluster
      gx = -1.28 + rand() * 0.98;
      gy = -0.68 + rand() * 0.78;
      gz = 0.68 + rand() * 1.15;
    } else if (gi < 26) {
      // Upper canopy & right bridge
      gx = -0.25 + rand() * 1.55;
      gy = -0.72 + rand() * 0.62;
      gz = 0.85 + rand() * 1.25;
    } else {
      // Mid-to-deep connecting mesh across viewport
      gx = (rand() - 0.5) * 2.6;
      gy = -0.35 + rand() * 0.92;
      gz = 1.05 + rand() * 1.35;
    }
    graphNodes.push({
      bx: gx, by: gy, bz: gz,
      x: gx, y: gy, z: gz,
      ampX: 0.018 + rand() * 0.032,
      ampY: 0.015 + rand() * 0.028,
      ampZ: 0.03 + rand() * 0.05,
      spd: 0.22 + rand() * 0.35,
      phase: rand() * Math.PI * 2,
      r: gi % 6 === 0 ? 4.4 : (2.1 + rand() * 2.1),
      hub: gi % 6 === 0,
      tone: gi % 3 === 0 ? "accent" : (gi % 3 === 1 ? "data" : "muted"),
      label: gi < graphLabels.length ? graphLabels[gi] : null,
      ping: 0,
      neighbors: []
    });
  }

  // Build organic 3D adjacency graph
  var graphEdges = [];
  var edgeSet = {};
  for (var a = 0; a < NODE_COUNT; a++) {
    var dists = [];
    for (var b = 0; b < NODE_COUNT; b++) {
      if (a === b) continue;
      var dx = graphNodes[a].bx - graphNodes[b].bx;
      var dy = graphNodes[a].by - graphNodes[b].by;
      var dz = (graphNodes[a].bz - graphNodes[b].bz) * 0.65;
      var d2 = dx * dx + dy * dy + dz * dz;
      if (d2 < 0.44) dists.push({ idx: b, d2: d2 });
    }
    dists.sort(function (u, v) { return u.d2 - v.d2; });
    var maxDeg = graphNodes[a].hub ? 4 : 2;
    for (var k = 0; k < Math.min(maxDeg, dists.length); k++) {
      var nb = dists[k].idx;
      var key = a < nb ? a + ":" + nb : nb + ":" + a;
      if (!edgeSet[key]) {
        edgeSet[key] = true;
        graphEdges.push({ a: a, b: nb, accent: (graphNodes[a].hub || graphNodes[nb].hub) });
        graphNodes[a].neighbors.push(nb);
        graphNodes[nb].neighbors.push(a);
      }
    }
  }

  // Animated graph traversal packets (1..3 OUTBOUND pulses)
  var pulses = [];
  for (var pi = 0; pi < 14; pi++) {
    var startNode = Math.floor(rand() * NODE_COUNT);
    var nbs = graphNodes[startNode].neighbors;
    var endNode = nbs.length ? nbs[Math.floor(rand() * nbs.length)] : (startNode + 1) % NODE_COUNT;
    pulses.push({
      from: startNode,
      to: endNode,
      t: rand(),
      speed: 0.24 + rand() * 0.28,
      tone: pi % 2 === 0 ? "accent" : "data"
    });
  }

  // ---------------------------------------------------------------------------
  // Scene Entities: Floating 3D Translucent JSON Document Shards
  // ---------------------------------------------------------------------------
  var docShards = [
    {
      bx: 0.94, by: -0.46, bz: 0.78, w: 174, h: 98,
      tag: "orders/ord_91a",
      lines: [
        { k: "_key", v: "\"ord_91a\"", c: "str" },
        { k: "region", v: "\"eu-west\"", c: "data" },
        { k: "total", v: "420.50", c: "accent" }
      ],
      phase: 0.2, linkNode: 15
    },
    {
      bx: 1.16, by: -0.10, bz: 1.06, w: 162, h: 88,
      tag: "hosts/eu-04",
      lines: [
        { k: "cpu", v: "72.5", c: "accent" },
        { k: "mem_mb", v: "854", c: "data" },
        { k: "engine", v: "\"solistore\"", c: "str" }
      ],
      phase: 1.7, linkNode: 19
    },
    {
      bx: -1.04, by: -0.14, bz: 0.94, w: 164, h: 90,
      tag: "users/ana",
      lines: [
        { k: "role", v: "\"editor\"", c: "str" },
        { k: "hops", v: "1..3", c: "accent" },
        { k: "active", v: "true", c: "data" }
      ],
      phase: 3.1, linkNode: 4
    },
    {
      bx: 0.36, by: -0.58, bz: 1.38, w: 152, h: 80,
      tag: "events/ts_7c",
      lines: [
        { k: "bucket", v: "\"1m\"", c: "str" },
        { k: "hits", v: "733576", c: "accent" }
      ],
      phase: 4.4, linkNode: 20
    },
    {
      bx: -0.46, by: -0.56, bz: 1.52, w: 146, h: 76,
      tag: "articles/v8",
      lines: [
        { k: "bm25", v: "0.94", c: "data" },
        { k: "vec", v: "[0.82, …]", c: "accent" }
      ],
      phase: 2.3, linkNode: 8
    },
    {
      bx: 0.92, by: 0.28, bz: 1.24, w: 158, h: 84,
      tag: "tx/commit_41",
      lines: [
        { k: "fsync", v: "true", c: "str" },
        { k: "seq", v: "15800412", c: "data" }
      ],
      phase: 5.2, linkNode: 24
    },
    {
      bx: -0.96, by: 0.30, bz: 1.34, w: 150, h: 80,
      tag: "metrics/col_2",
      lines: [
        { k: "codec", v: "\"zstd\"", c: "str" },
        { k: "rows", v: "10000000", c: "accent" }
      ],
      phase: 0.9, linkNode: 11
    }
  ];

  // ---------------------------------------------------------------------------
  // Scene Entities: Supporting Models (Vectors, Columnar, Search, Geo)
  // ---------------------------------------------------------------------------
  // Vectors: 3D HNSW cluster points around (0.86, 0.34, 0.95)
  var vectorPoints = [];
  for (var vi = 0; vi < 18; vi++) {
    var theta = rand() * Math.PI * 2;
    var phi = Math.acos(2 * rand() - 1);
    var rad = 0.08 + rand() * 0.22;
    vectorPoints.push({
      ox: Math.sin(phi) * Math.cos(theta) * rad,
      oy: Math.sin(phi) * Math.sin(theta) * rad * 0.85,
      oz: Math.cos(phi) * rad,
      nearest: vi < 5,
      phase: rand() * Math.PI * 2
    });
  }

  // Columnar: vertical compressed strata columns across the lower perspective floor
  var colBars = [];
  for (var ci = 0; ci < 11; ci++) {
    colBars.push({
      x: -0.92 + ci * 0.12,
      z: 0.90 + (ci % 3) * 0.22,
      h: 0.16 + rand() * 0.25,
      segments: 3 + Math.floor(rand() * 3),
      phase: rand() * Math.PI * 2
    });
  }

  // Full-text Search: token stream rows across the visible upper-center gap
  var searchRows = [
    { x: -0.22, y: -0.46, z: 1.04, tokens: [46, 30, 58, 36, 42], hit: 2 },
    { x: -0.14, y: -0.37, z: 1.14, tokens: [34, 66, 28, 48, 36], hit: 1 },
    { x: -0.26, y: -0.28, z: 1.24, tokens: [54, 32, 46, 40, 34], hit: 3 }
  ];

  // ---------------------------------------------------------------------------
  // Time-series waveform evaluator (continuous organic multi-harmonic telemetry)
  // ---------------------------------------------------------------------------
  function tsValue(u, t, layerIdx) {
    // u in [0, 1] across viewport width
    var speed = layerIdx === 0 ? 0.55 : (layerIdx === 1 ? 0.38 : 0.24);
    var shift = t * speed;
    var w1 = Math.sin(u * 10.5 - shift * 1.4 + layerIdx * 1.7) * 0.055;
    var w2 = Math.sin(u * 23.0 - shift * 2.1 + layerIdx * 0.9) * 0.026;
    var w3 = Math.cos(u * 5.2 + shift * 0.65 + layerIdx * 2.4) * 0.036;
    // Traveling ingestion burst spikes
    var b1pos = ((shift * 0.16 + layerIdx * 0.37) % 1.4) - 0.2;
    var d1 = (u - b1pos);
    var burst1 = Math.exp(-d1 * d1 * 95) * (layerIdx === 0 ? 0.095 : 0.065);
    var b2pos = (((shift * 0.11 + 0.55 + layerIdx * 0.29) % 1.4) - 0.2);
    var d2 = (u - b2pos);
    var burst2 = Math.exp(-d2 * d2 * 130) * (layerIdx === 0 ? 0.07 : 0.045);
    return w1 + w2 + w3 + burst1 + burst2;
  }

  // ---------------------------------------------------------------------------
  // Drawing Helpers
  // ---------------------------------------------------------------------------
  function drawRoundRect(x, y, w, h, r) {
    var rad = Math.min(r, w * 0.5, h * 0.5);
    ctx.beginPath();
    ctx.moveTo(x + rad, y);
    ctx.lineTo(x + w - rad, y);
    ctx.quadraticCurveTo(x + w, y, x + w, y + rad);
    ctx.lineTo(x + w, y + h - rad);
    ctx.quadraticCurveTo(x + w, y + h, x + w - rad, y + h);
    ctx.lineTo(x + rad, y + h);
    ctx.quadraticCurveTo(x, y + h, x, y + h - rad);
    ctx.lineTo(x, y + rad);
    ctx.quadraticCurveTo(x, y, x + rad, y);
    ctx.closePath();
  }

  // ---------------------------------------------------------------------------
  // Layer Renderers
  // ---------------------------------------------------------------------------

  // 0. Perspective Architectural Floor Grid
  function drawPerspectiveGrid(t) {
    var floorY = 0.54;
    var gridAlpha = theme.isLight ? 0.11 : 0.13;
    ctx.lineWidth = 1;

    // Depth lines receding toward horizon
    for (var gx = -12; gx <= 12; gx++) {
      var xw = gx * 0.24;
      var pNear = project(xw, floorY, 0.55);
      var pFar = project(xw, floorY, 2.9);
      var distFade = Math.max(0, 1 - Math.abs(gx) / 13);
      var grad = ctx.createLinearGradient(pNear.x, pNear.y, pFar.x, pFar.y);
      grad.addColorStop(0, rgba(theme.rule, gridAlpha * 1.15 * distFade));
      grad.addColorStop(0.65, rgba(theme.rule, gridAlpha * 0.55 * distFade));
      grad.addColorStop(1, rgba(theme.rule, 0));
      ctx.strokeStyle = grad;
      ctx.beginPath();
      ctx.moveTo(pNear.x, pNear.y);
      ctx.lineTo(pFar.x, pFar.y);
      ctx.stroke();
    }

    // Horizontal latitude lines drifting softly forward for subtle motion depth
    var zOffset = (t * 0.08) % 0.24;
    for (var gz = 0; gz < 11; gz++) {
      var zw = 0.58 + gz * 0.24 - zOffset;
      if (zw < 0.45) continue;
      var pL = project(-2.8, floorY, zw);
      var pR = project(2.8, floorY, zw);
      var zFade = Math.max(0, 1 - (zw - 0.5) / 2.35);
      ctx.strokeStyle = rgba(theme.rule, gridAlpha * zFade * 0.9);
      ctx.beginPath();
      ctx.moveTo(pL.x, pL.y);
      ctx.lineTo(pR.x, pR.y);
      ctx.stroke();
    }
  }

  // 0b. Ambient 3D Depth Dust Particles
  function drawDust(t) {
    var baseAlpha = theme.isLight ? 0.26 : 0.36;
    for (var i = 0; i < dust.length; i++) {
      var p = dust[i];
      if (!reduceMotion) {
        p.x += p.vx * 0.016;
        p.y += p.vy * 0.016;
        if (p.y < -0.95) p.y = 0.95;
        if (p.x < -1.55) p.x = 1.55;
        if (p.x > 1.55) p.x = -1.55;
      }
      var pr = project(p.x, p.y, p.z);
      if (pr.x < -20 || pr.x > width + 20 || pr.y < -20 || pr.y > height + 20) continue;
      var twinkle = 0.55 + 0.45 * Math.sin(t * 1.4 + p.phase);
      var col = p.tone === "accent" ? theme.accent : (p.tone === "data" ? theme.data : theme.text3);
      var rad = Math.max(0.7, p.r * pr.s);
      ctx.fillStyle = rgba(col, baseAlpha * pr.fade * twinkle);
      ctx.beginPath();
      ctx.arc(pr.x, pr.y, rad, 0, Math.PI * 2);
      ctx.fill();
    }
  }

  // 1. Geo Horizon Arcs (top-center deep plane)
  function drawGeo(t, w) {
    if (w < 0.05) return;
    var cx = 0.02, cy = -0.36, cz = 1.58;
    var c = project(cx, cy, cz);
    var rx = 250 * c.s;
    var ry = 82 * c.s;
    var alpha = (theme.isLight ? 0.32 : 0.38) * w;

    ctx.save();
    ctx.translate(c.x, c.y);

    // Tilted latitude ellipses
    ctx.lineWidth = 1.05;
    ctx.strokeStyle = rgba(theme.rule, alpha * 0.95);
    ctx.beginPath();
    ctx.ellipse(0, 0, rx, ry, -0.14, 0, Math.PI * 2);
    ctx.stroke();

    ctx.strokeStyle = rgba(theme.data, alpha * 0.48);
    ctx.beginPath();
    ctx.ellipse(0, 0, rx * 0.62, ry * 1.85, 0.34, 0, Math.PI * 2);
    ctx.stroke();

    // Animated geodesic trajectory arc
    ctx.strokeStyle = rgba(theme.data, alpha * 1.15);
    ctx.lineWidth = 1.35;
    ctx.setLineDash([5, 9]);
    ctx.lineDashOffset = -t * 22;
    ctx.beginPath();
    ctx.moveTo(-rx * 0.85, ry * 0.25);
    ctx.quadraticCurveTo(0, -ry * 1.35, rx * 0.82, -ry * 0.18);
    ctx.stroke();
    ctx.setLineDash([]);

    // Proximity ping rings
    var pingT = (t * 0.36) % 1;
    var px = rx * 0.26, py = -ry * 0.42;
    ctx.strokeStyle = rgba(theme.accent, alpha * (1 - pingT) * 1.4);
    ctx.lineWidth = 1.2;
    ctx.beginPath();
    ctx.arc(px, py, 6 + pingT * 34 * c.s, 0, Math.PI * 2);
    ctx.stroke();

    ctx.fillStyle = rgba(theme.accent, alpha * 1.7);
    ctx.beginPath();
    ctx.arc(px, py, 3.2 * c.s, 0, Math.PI * 2);
    ctx.fill();

    if (w > 1.05) {
      ctx.font = "500 10px 'JetBrains Mono', monospace";
      ctx.fillStyle = rgba(theme.accentBright, (w - 1.0) * 1.8);
      ctx.fillText("GEO_DISTANCE < 12km", px + 10, py - 6);
    }

    ctx.restore();
  }

  // 2. Columnar Storage Strata (lower-left depth)
  function drawColumnar(t, w) {
    if (w < 0.05) return;
    var floorY = 0.54;
    var alpha = (theme.isLight ? 0.34 : 0.44) * w;

    for (var i = 0; i < colBars.length; i++) {
      var b = colBars[i];
      var breathe = 1 + 0.08 * Math.sin(t * 1.1 + b.phase);
      var bh = b.h * breathe * (0.9 + 0.15 * w);
      var pBot = project(b.x, floorY, b.z);
      var pTop = project(b.x, floorY - bh, b.z);
      var bw = Math.max(8, 22 * pBot.s);
      var hPx = Math.max(12, pBot.y - pTop.y);
      var xPx = pTop.x - bw * 0.5;
      var yPx = pTop.y;

      var grad = ctx.createLinearGradient(xPx, yPx, xPx, pBot.y);
      var isAccent = i % 3 === 1;
      var col = isAccent ? theme.accent : theme.data;
      grad.addColorStop(0, rgba(col, alpha * 0.42 * pBot.fade));
      grad.addColorStop(1, rgba(col, alpha * 0.05 * pBot.fade));

      drawRoundRect(xPx, yPx, bw, hPx, 3);
      ctx.fillStyle = grad;
      ctx.fill();
      ctx.strokeStyle = rgba(isAccent ? theme.accent : theme.rule, alpha * 0.85 * pBot.fade);
      ctx.lineWidth = 1;
      ctx.stroke();

      // Compressed typed chunk horizontal seams
      for (var s = 1; s < b.segments; s++) {
        var sy = yPx + (hPx / b.segments) * s;
        ctx.strokeStyle = rgba(col, alpha * 0.55 * pBot.fade);
        ctx.beginPath();
        ctx.moveTo(xPx + 2, sy);
        ctx.lineTo(xPx + bw - 2, sy);
        ctx.stroke();
      }

      // Animated vertical scan highlight when focused
      if (w > 0.85) {
        var scanP = ((t * 0.45 + b.phase) % 1);
        var scanY = yPx + scanP * hPx;
        ctx.strokeStyle = rgba(theme.accentBright, alpha * 0.95 * pBot.fade);
        ctx.lineWidth = 1.5;
        ctx.beginPath();
        ctx.moveTo(xPx, scanY);
        ctx.lineTo(xPx + bw, scanY);
        ctx.stroke();
      }
    }
  }

  // 3. Full-Text Token Stream & BM25 Links (mid-left depth)
  function drawSearch(t, w) {
    if (w < 0.05) return;
    var alpha = (theme.isLight ? 0.34 : 0.44) * w;
    var hitCenters = [];

    for (var r = 0; r < searchRows.length; r++) {
      var row = searchRows[r];
      var base = project(row.x, row.y, row.z);
      var curX = base.x;
      var barH = Math.max(6, 9 * base.s);
      for (var k = 0; k < row.tokens.length; k++) {
        var tw = row.tokens[k] * base.s;
        var isHit = k === row.hit;
        var pulse = 0.65 + 0.35 * Math.sin(t * 2.1 + r * 1.4 + k);
        drawRoundRect(curX, base.y, tw, barH, 3);
        ctx.fillStyle = rgba(isHit ? theme.accent : theme.surface, alpha * (isHit ? 0.42 * pulse : 0.55) * base.fade);
        ctx.fill();
        ctx.strokeStyle = rgba(isHit ? theme.accent : theme.rule, alpha * (isHit ? 1.1 : 0.7) * base.fade);
        ctx.lineWidth = 1;
        ctx.stroke();
        if (isHit) {
          hitCenters.push({ x: curX + tw * 0.5, y: base.y + barH * 0.5, fade: base.fade });
        }
        curX += tw + 7 * base.s;
      }
    }

    if (hitCenters.length >= 2) {
      ctx.strokeStyle = rgba(theme.accent, alpha * 0.95);
      ctx.lineWidth = 1.3;
      ctx.setLineDash([4, 6]);
      ctx.lineDashOffset = -t * 18;
      ctx.beginPath();
      ctx.moveTo(hitCenters[0].x, hitCenters[0].y);
      for (var h = 1; h < hitCenters.length; h++) {
        var prev = hitCenters[h - 1];
        var curr = hitCenters[h];
        ctx.quadraticCurveTo((prev.x + curr.x) * 0.5 + 16, (prev.y + curr.y) * 0.5, curr.x, curr.y);
      }
      ctx.stroke();
      ctx.setLineDash([]);
    }
  }

  // 4. Vectors: 3D HNSW Embedding Cluster (lower-right open depth)
  function drawVectors(t, w) {
    if (w < 0.05) return;
    var cx = 0.78, cy = 0.36, cz = 0.90;
    var center = project(cx, cy, cz);
    var alpha = (theme.isLight ? 0.36 : 0.48) * w;

    // Outer HNSW search radius rings
    var ringPulse = (t * 0.32) % 1;
    ctx.strokeStyle = rgba(theme.data, alpha * 0.38 * center.fade);
    ctx.lineWidth = 1;
    ctx.setLineDash([3, 6]);
    ctx.beginPath();
    ctx.arc(center.x, center.y, 96 * center.s, 0, Math.PI * 2);
    ctx.stroke();
    ctx.setLineDash([]);

    ctx.strokeStyle = rgba(theme.data, alpha * (1 - ringPulse) * 0.85 * center.fade);
    ctx.lineWidth = 1.25;
    ctx.beginPath();
    ctx.arc(center.x, center.y, (28 + ringPulse * 78) * center.s, 0, Math.PI * 2);
    ctx.stroke();

    // Rotate 3D embedding cloud smoothly
    var rotY = t * 0.24;
    var cosR = Math.cos(rotY), sinR = Math.sin(rotY);

    for (var i = 0; i < vectorPoints.length; i++) {
      var vp = vectorPoints[i];
      var rx = vp.ox * cosR - vp.oz * sinR;
      var rz = vp.ox * sinR + vp.oz * cosR;
      var pp = project(cx + rx, cy + vp.oy, cz + rz);

      if (vp.nearest) {
        ctx.strokeStyle = rgba(theme.data, alpha * 0.72 * pp.fade);
        ctx.lineWidth = 1.15;
        ctx.beginPath();
        ctx.moveTo(center.x, center.y);
        ctx.lineTo(pp.x, pp.y);
        ctx.stroke();
      }

      var r = (vp.nearest ? 3.2 : 2.0) * pp.s;
      ctx.fillStyle = rgba(vp.nearest ? theme.data : theme.text3, alpha * (vp.nearest ? 1.35 : 0.7) * pp.fade);
      ctx.beginPath();
      ctx.arc(pp.x, pp.y, Math.max(1.2, r), 0, Math.PI * 2);
      ctx.fill();
    }

    // Query vector centroid
    ctx.fillStyle = rgba(theme.accent, alpha * 1.6 * center.fade);
    ctx.beginPath();
    ctx.arc(center.x, center.y, Math.max(3, 4.8 * center.s), 0, Math.PI * 2);
    ctx.fill();

    if (w > 1.05) {
      ctx.font = "500 10px 'JetBrains Mono', monospace";
      ctx.fillStyle = rgba(theme.data, (w - 1.0) * 1.9);
      ctx.fillText("topK=5 · cos 0.94", center.x + 12, center.y - 10);
    }
  }

  // 5. Continuous 3D Multi-Ribbon Time-Series Waveform (full width, 3 depth planes)
  var tsAnchorPoints = []; // exported sample crest points for cross-model threads

  function drawTimeSeries(t, w) {
    tsAnchorPoints.length = 0;
    if (w < 0.05) return;

    var layers = [
      { z: 1.56, baseY: 0.34, col: theme.rule, fillA: 0.04, strokeA: 0.28, width: 1.0, buckets: false },
      { z: 1.08, baseY: 0.40, col: theme.data, fillA: 0.10, strokeA: 0.56, width: 1.4, buckets: false },
      { z: 0.74, baseY: 0.44, col: theme.accent, fillA: 0.14, strokeA: 0.82, width: 1.85, buckets: true }
    ];

    var lightScale = theme.isLight ? 0.78 : 1.0;
    var ampBoost = 0.85 + w * 0.28;
    var samples = 76;

    for (var li = 0; li < layers.length; li++) {
      var L = layers[li];
      var pts = [];
      var baseFloor = project(0, L.baseY + 0.16, L.z).y;

      for (var si = 0; si <= samples; si++) {
        var u = si / samples;
        var wx = -1.65 + u * 3.3;
        var val = tsValue(u, t, 2 - li) * ampBoost;
        var wy = L.baseY - val;
        var pr = project(wx, wy, L.z);
        pts.push({ x: pr.x, y: pr.y, s: pr.s, fade: pr.fade, u: u, val: val });
      }

      // Vertical TIME_BUCKET telemetry columns beneath foreground ribbon
      if (L.buckets) {
        var bucketCount = 34;
        var bStep = Math.floor(samples / bucketCount);
        for (var bi = 2; bi < samples - 1; bi += bStep) {
          var bp = pts[bi];
          if (bp.x < -10 || bp.x > width + 10) continue;
          var colH = Math.max(4, baseFloor - bp.y);
          var colAlpha = (0.09 + Math.max(0, bp.val) * 1.4) * w * lightScale;
          ctx.strokeStyle = rgba(theme.accent, Math.min(0.45, colAlpha));
          ctx.lineWidth = Math.max(1, 1.3 * bp.s);
          ctx.beginPath();
          ctx.moveTo(bp.x, bp.y + 4);
          ctx.lineTo(bp.x, bp.y + colH * 0.78);
          ctx.stroke();

          // Tiny tick cap at floor
          ctx.fillStyle = rgba(theme.accent, Math.min(0.55, colAlpha * 1.3));
          ctx.fillRect(bp.x - 1.5, bp.y + colH * 0.78, 3, 1.5);
        }
      }

      // Smooth translucent ribbon area fill
      ctx.beginPath();
      ctx.moveTo(pts[0].x, baseFloor);
      ctx.lineTo(pts[0].x, pts[0].y);
      for (var i = 1; i < pts.length - 1; i++) {
        var xc = (pts[i].x + pts[i + 1].x) * 0.5;
        var yc = (pts[i].y + pts[i + 1].y) * 0.5;
        ctx.quadraticCurveTo(pts[i].x, pts[i].y, xc, yc);
      }
      var last = pts[pts.length - 1];
      ctx.lineTo(last.x, last.y);
      ctx.lineTo(last.x, baseFloor);
      ctx.closePath();

      var minY = height;
      for (var m = 0; m < pts.length; m++) if (pts[m].y < minY) minY = pts[m].y;
      var fillGrad = ctx.createLinearGradient(0, minY, 0, baseFloor);
      fillGrad.addColorStop(0, rgba(L.col, L.fillA * w * lightScale));
      fillGrad.addColorStop(0.75, rgba(L.col, L.fillA * 0.25 * w * lightScale));
      fillGrad.addColorStop(1, rgba(L.col, 0));
      ctx.fillStyle = fillGrad;
      ctx.fill();

      // Glowing waveform spine
      ctx.beginPath();
      ctx.moveTo(pts[0].x, pts[0].y);
      for (var j = 1; j < pts.length - 1; j++) {
        var xm = (pts[j].x + pts[j + 1].x) * 0.5;
        var ym = (pts[j].y + pts[j + 1].y) * 0.5;
        ctx.quadraticCurveTo(pts[j].x, pts[j].y, xm, ym);
      }
      ctx.lineTo(last.x, last.y);

      // Soft bloom understroke in dark mode
      if (!theme.isLight && li > 0) {
        ctx.strokeStyle = rgba(L.col, L.strokeA * 0.24 * w);
        ctx.lineWidth = L.width * 4.2;
        ctx.stroke();
      }
      ctx.strokeStyle = rgba(L.col, L.strokeA * w * lightScale);
      ctx.lineWidth = L.width;
      ctx.stroke();

      // Live glowing sample crests + moving scanhead on foreground ribbon
      if (li === 2) {
        var scanIdx = Math.floor(((t * 0.14) % 1) * (pts.length - 1));
        var sp = pts[scanIdx];
        if (sp) {
          var halo = ctx.createRadialGradient(sp.x, sp.y, 1, sp.x, sp.y, 26);
          halo.addColorStop(0, rgba(theme.accentBright, 0.72 * w * lightScale));
          halo.addColorStop(1, rgba(theme.accent, 0));
          ctx.fillStyle = halo;
          ctx.beginPath();
          ctx.arc(sp.x, sp.y, 26, 0, Math.PI * 2);
          ctx.fill();

          ctx.fillStyle = rgba(theme.text, 0.9 * w * lightScale);
          ctx.beginPath();
          ctx.arc(sp.x, sp.y, 2.8, 0, Math.PI * 2);
          ctx.fill();
        }

        // Local crest markers + save anchor points for cross-model threads
        for (var c = 6; c < pts.length - 6; c += 10) {
          var cp = pts[c];
          if (cp.val > 0.04) {
            tsAnchorPoints.push(cp);
            ctx.fillStyle = rgba(theme.accentBright, 0.82 * w * lightScale);
            ctx.beginPath();
            ctx.arc(cp.x, cp.y, 2.6, 0, Math.PI * 2);
            ctx.fill();

            if (w > 1.05 && c % 20 === 6) {
              ctx.font = "500 10px 'JetBrains Mono', monospace";
              ctx.fillStyle = rgba(theme.accentBright, (w - 1.0) * 1.9);
              ctx.fillText("bucket " + Math.round(620 + cp.val * 1200) + "k/s", cp.x + 8, cp.y - 8);
            }
          }
        }
      }
    }
  }

  // 6. Living 3D Graph Constellation + Traversal Pulses
  var projectedNodes = new Array(NODE_COUNT);

  function drawGraph(t, dt, w) {
    // Always project nodes so cross-model links can attach cleanly
    for (var i = 0; i < NODE_COUNT; i++) {
      var n = graphNodes[i];
      n.x = n.bx + Math.sin(t * n.spd + n.phase) * n.ampX;
      n.y = n.by + Math.cos(t * n.spd * 0.85 + n.phase * 1.3) * n.ampY;
      n.z = n.bz + Math.sin(t * n.spd * 0.6 + n.phase * 0.7) * n.ampZ;
      if (n.ping > 0) n.ping = Math.max(0, n.ping - dt * 1.35);
      projectedNodes[i] = project(n.x, n.y, n.z);
    }

    if (w < 0.05) return;
    var lightScale = theme.isLight ? 0.78 : 1.0;

    // Edges
    for (var ei = 0; ei < graphEdges.length; ei++) {
      var e = graphEdges[ei];
      var pa = projectedNodes[e.a];
      var pb = projectedNodes[e.b];
      if ((pa.x < -80 && pb.x < -80) || (pa.x > width + 80 && pb.x > width + 80)) continue;
      var fade = Math.min(pa.fade, pb.fade);
      var edgeCol = e.accent ? theme.data : theme.rule;
      var edgeAlpha = (e.accent ? 0.24 : 0.30) * fade * w * lightScale;
      ctx.strokeStyle = rgba(edgeCol, edgeAlpha);
      ctx.lineWidth = e.accent ? 1.15 : 0.9;
      ctx.beginPath();
      ctx.moveTo(pa.x, pa.y);
      ctx.lineTo(pb.x, pb.y);
      ctx.stroke();
    }

    // Cursor proximity magnetic filaments (subtle tactile immersion)
    if (pointer.active && !reduceMotion) {
      var proxRadius = 190;
      for (var ci = 0; ci < NODE_COUNT; ci++) {
        var pn = projectedNodes[ci];
        var ddx = pn.x - pointer.sx;
        var ddy = pn.y - pointer.sy;
        var dist = Math.sqrt(ddx * ddx + ddy * ddy);
        if (dist < proxRadius) {
          var prox = (1 - dist / proxRadius);
          ctx.strokeStyle = rgba(theme.accent, prox * prox * 0.34 * w * lightScale);
          ctx.lineWidth = 1.05;
          ctx.beginPath();
          ctx.moveTo(pn.x, pn.y);
          ctx.lineTo(pointer.sx, pointer.sy);
          ctx.stroke();
        }
      }
    }

    // Multi-hop traversal packets with luminous comet tails
    var speedMult = w > 1.05 ? 1.55 : 1.0;
    for (var pi = 0; pi < pulses.length; pi++) {
      var p = pulses[pi];
      if (!reduceMotion) {
        p.t += dt * p.speed * speedMult;
        if (p.t >= 1) {
          p.t -= 1;
          graphNodes[p.to].ping = 1.0;
          var prevFrom = p.from;
          p.from = p.to;
          var nbs = graphNodes[p.from].neighbors;
          if (nbs.length > 0) {
            // Prefer moving forward (avoid immediate bounce-back when possible)
            var pick = nbs[Math.floor(rand() * nbs.length)];
            if (pick === prevFrom && nbs.length > 1) {
              pick = nbs[(nbs.indexOf(pick) + 1) % nbs.length];
            }
            p.to = pick;
          }
        }
      }

      var pf = projectedNodes[p.from];
      var pt = projectedNodes[p.to];
      var px = pf.x + (pt.x - pf.x) * p.t;
      var py = pf.y + (pt.y - pf.y) * p.t;
      var tailT = Math.max(0, p.t - 0.24);
      var tx = pf.x + (pt.x - pf.x) * tailT;
      var ty = pf.y + (pt.y - pf.y) * tailT;
      var pFade = Math.min(pf.fade, pt.fade);
      var col = p.tone === "accent" ? theme.accentBright : theme.data;

      var tGrad = ctx.createLinearGradient(tx, ty, px, py);
      tGrad.addColorStop(0, rgba(col, 0));
      tGrad.addColorStop(1, rgba(col, 0.85 * pFade * w * lightScale));
      ctx.strokeStyle = tGrad;
      ctx.lineWidth = 2.0 * Math.max(0.6, pf.s);
      ctx.beginPath();
      ctx.moveTo(tx, ty);
      ctx.lineTo(px, py);
      ctx.stroke();

      // Packet core glow
      var glowR = 8 * Math.max(0.65, pf.s);
      var pGrad = ctx.createRadialGradient(px, py, 0.5, px, py, glowR);
      pGrad.addColorStop(0, rgba(col, 0.95 * pFade * w * lightScale));
      pGrad.addColorStop(1, rgba(col, 0));
      ctx.fillStyle = pGrad;
      ctx.beginPath();
      ctx.arc(px, py, glowR, 0, Math.PI * 2);
      ctx.fill();
    }

    // Nodes (vertices) + arrival ripple rings
    for (var ni = 0; ni < NODE_COUNT; ni++) {
      var node = graphNodes[ni];
      var pr = projectedNodes[ni];
      if (pr.x < -40 || pr.x > width + 40 || pr.y < -40 || pr.y > height + 40) continue;

      var rad = Math.max(1.5, node.r * pr.s);
      var nCol = node.tone === "accent" ? theme.accent : (node.tone === "data" ? theme.data : theme.text2);

      // Arrival ping ripple
      if (node.ping > 0.02) {
        var rp = 1 - node.ping;
        ctx.strokeStyle = rgba(nCol, node.ping * 0.72 * pr.fade * w * lightScale);
        ctx.lineWidth = 1.25;
        ctx.beginPath();
        ctx.arc(pr.x, pr.y, rad + rp * 20 * pr.s, 0, Math.PI * 2);
        ctx.stroke();
      }

      // Soft halo for hubs
      if (node.hub) {
        var hGrad = ctx.createRadialGradient(pr.x, pr.y, rad * 0.5, pr.x, pr.y, rad * 4.5);
        hGrad.addColorStop(0, rgba(nCol, 0.36 * pr.fade * w * lightScale));
        hGrad.addColorStop(1, rgba(nCol, 0));
        ctx.fillStyle = hGrad;
        ctx.beginPath();
        ctx.arc(pr.x, pr.y, rad * 4.5, 0, Math.PI * 2);
        ctx.fill();
      }

      // Vertex core
      ctx.fillStyle = rgba(theme.surface, 0.92 * pr.fade);
      ctx.beginPath();
      ctx.arc(pr.x, pr.y, rad + 1.2, 0, Math.PI * 2);
      ctx.fill();

      ctx.strokeStyle = rgba(nCol, (node.hub ? 0.95 : 0.62) * pr.fade * w * lightScale);
      ctx.lineWidth = node.hub ? 1.5 : 1.1;
      ctx.stroke();

      ctx.fillStyle = rgba(nCol, (node.hub ? 0.95 : 0.65) * pr.fade * w * lightScale);
      ctx.beginPath();
      ctx.arc(pr.x, pr.y, Math.max(1.1, rad * 0.55), 0, Math.PI * 2);
      ctx.fill();

      // Subtle micro-labels when Graph model is focused
      if (node.label && w > 1.06 && pr.fade > 0.55) {
        ctx.font = "500 10px 'JetBrains Mono', monospace";
        ctx.fillStyle = rgba(theme.text2, (w - 1.0) * 1.75 * pr.fade);
        ctx.fillText(node.label, pr.x + rad + 6, pr.y + 3);
      }
    }
  }

  // 7. Floating 3D Translucent JSON Document Shards + Cross-Model Filaments
  function drawDocuments(t, w) {
    if (w < 0.05) return;
    var lightScale = theme.isLight ? 0.85 : 1.0;

    // Sort back-to-front by Z so closer shards cleanly overlap distant ones
    var sorted = docShards.slice().sort(function (a, b) { return b.bz - a.bz; });

    for (var i = 0; i < sorted.length; i++) {
      var d = sorted[i];
      // Pull slightly closer in Z when Documents model is focused
      var zPull = w > 1.0 ? (w - 1.0) * 0.24 : 0;
      var x = d.bx + Math.sin(t * 0.26 + d.phase) * 0.028;
      var y = d.by + Math.cos(t * 0.34 + d.phase * 1.2) * 0.025;
      var z = Math.max(0.5, d.bz - zPull);
      var pr = project(x, y, z);

      var cw = d.w * pr.s;
      var ch = d.h * pr.s;
      if (cw < 48 || pr.x + cw < -40 || pr.x - cw > width + 40) continue;

      var rx = pr.x - cw * 0.5;
      var ry = pr.y - ch * 0.5;
      var cardAlpha = Math.min(1, pr.fade * w * lightScale);

      // Cross-model curved filament linking this document shard to its graph vertex
      if (d.linkNode != null && projectedNodes[d.linkNode]) {
        var gn = projectedNodes[d.linkNode];
        var linkA = 0.16 * Math.min(pr.fade, gn.fade) * Math.min(w, weights.graphs) * lightScale;
        if (linkA > 0.015) {
          ctx.strokeStyle = rgba(theme.accent, linkA);
          ctx.lineWidth = 1;
          ctx.setLineDash([3, 6]);
          ctx.lineDashOffset = -t * 14;
          ctx.beginPath();
          ctx.moveTo(pr.x, pr.y);
          ctx.quadraticCurveTo((pr.x + gn.x) * 0.5, Math.min(pr.y, gn.y) - 24, gn.x, gn.y);
          ctx.stroke();
          ctx.setLineDash([]);
        }
      }

      // Cross-model thread from lower document shards to a nearby time-series crest
      if (i % 2 === 0 && tsAnchorPoints.length > 0) {
        var tsP = tsAnchorPoints[i % tsAnchorPoints.length];
        var dxT = tsP.x - pr.x;
        var dyT = tsP.y - pr.y;
        if (dxT * dxT + dyT * dyT < 420 * 420) {
          ctx.strokeStyle = rgba(theme.data, 0.14 * pr.fade * Math.min(w, weights.timeseries) * lightScale);
          ctx.lineWidth = 0.95;
          ctx.setLineDash([2, 6]);
          ctx.beginPath();
          ctx.moveTo(pr.x, ry + ch);
          ctx.quadraticCurveTo(pr.x, (ry + ch + tsP.y) * 0.5, tsP.x, tsP.y);
          ctx.stroke();
          ctx.setLineDash([]);
        }
      }

      // Translucent glass card body
      ctx.save();
      drawRoundRect(rx, ry, cw, ch, Math.max(5, 8 * pr.s));
      ctx.fillStyle = rgba(theme.surface, (theme.isLight ? 0.62 : 0.44) * cardAlpha);
      ctx.fill();

      // Architectural border + top specular rim
      ctx.strokeStyle = rgba(w > 1.05 ? theme.accent : theme.rule, (w > 1.05 ? 0.62 : 0.52) * cardAlpha);
      ctx.lineWidth = Math.max(0.8, 1.05 * pr.s);
      ctx.stroke();

      // Top highlight bar
      ctx.strokeStyle = rgba(theme.accent, 0.36 * cardAlpha);
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.moveTo(rx + 10 * pr.s, ry + 0.5);
      ctx.lineTo(rx + cw * 0.58, ry + 0.5);
      ctx.stroke();

      // Header row (dot + collection/_key)
      var padX = 11 * pr.s;
      var headerY = ry + 15 * pr.s;
      ctx.fillStyle = rgba(theme.accent, 0.85 * cardAlpha);
      ctx.beginPath();
      ctx.arc(rx + padX, headerY - 3 * pr.s, Math.max(1.8, 2.6 * pr.s), 0, Math.PI * 2);
      ctx.fill();

      var fontSize = Math.max(7.5, Math.min(11.5, 9.8 * pr.s));
      ctx.font = "500 " + fontSize.toFixed(1) + "px 'JetBrains Mono', monospace";
      ctx.fillStyle = rgba(theme.text3, 0.86 * cardAlpha);
      ctx.fillText(d.tag, rx + padX + 7 * pr.s, headerY);

      // Subtle divider
      ctx.strokeStyle = rgba(theme.rule, 0.38 * cardAlpha);
      ctx.beginPath();
      ctx.moveTo(rx + 6 * pr.s, headerY + 6 * pr.s);
      ctx.lineTo(rx + cw - 6 * pr.s, headerY + 6 * pr.s);
      ctx.stroke();

      // Animated SDBQL scan highlight sweeping across JSON fields
      var scanLine = Math.floor(((t * 0.65 + d.phase) % (d.lines.length + 1.5)));

      // JSON key/value rows (rendered crisply on mid/near shards, geometric bars when tiny)
      var lineStartY = headerY + 18 * pr.s;
      var lineStep = 16.5 * pr.s;

      for (var li = 0; li < d.lines.length; li++) {
        var ln = d.lines[li];
        var ly = lineStartY + li * lineStep;
        if (ly > ry + ch - 6 * pr.s) break;

        if (li === scanLine) {
          ctx.fillStyle = rgba(theme.accent, (theme.isLight ? 0.10 : 0.14) * cardAlpha);
          ctx.fillRect(rx + 4 * pr.s, ly - fontSize * 0.88, cw - 8 * pr.s, lineStep * 0.85);
        }

        var vCol = ln.c === "accent" ? theme.accentBright : (ln.c === "str" ? theme.str : theme.data);
        if (fontSize >= 8.2) {
          ctx.fillStyle = rgba(theme.text2, 0.78 * cardAlpha);
          var keyStr = ln.k + ": ";
          ctx.fillText(keyStr, rx + padX, ly);
          var kw = ctx.measureText(keyStr).width;
          ctx.fillStyle = rgba(vCol, 0.86 * cardAlpha);
          ctx.fillText(ln.v, rx + padX + kw, ly);
        } else {
          // Far-plane minimalist geometric lines
          ctx.strokeStyle = rgba(theme.text3, 0.55 * cardAlpha);
          ctx.lineWidth = 1.4;
          ctx.beginPath();
          ctx.moveTo(rx + padX, ly - 2);
          ctx.lineTo(rx + padX + cw * 0.25, ly - 2);
          ctx.stroke();

          ctx.strokeStyle = rgba(vCol, 0.7 * cardAlpha);
          ctx.beginPath();
          ctx.moveTo(rx + padX + cw * 0.30, ly - 2);
          ctx.lineTo(rx + padX + cw * 0.68, ly - 2);
          ctx.stroke();
        }
      }

      ctx.restore();
    }
  }

  // ---------------------------------------------------------------------------
  // Ambient Volumetric Lighting (subtle depth glow following focus/pointer)
  // ---------------------------------------------------------------------------
  function drawAtmosphere(t) {
    var gx1 = width * (0.22 + 0.05 * Math.sin(t * 0.22) - cam.x * 0.3);
    var gy1 = height * (0.26 + 0.04 * Math.cos(t * 0.19) - cam.y * 0.3);
    var r1 = Math.max(width, height) * 0.44;
    var g1 = ctx.createRadialGradient(gx1, gy1, 0, gx1, gy1, r1);
    g1.addColorStop(0, rgba(theme.accent, theme.isLight ? 0.065 : 0.095));
    g1.addColorStop(1, rgba(theme.accent, 0));
    ctx.fillStyle = g1;
    ctx.fillRect(0, 0, width, height);

    var gx2 = width * (0.78 + 0.04 * Math.cos(t * 0.17) - cam.x * 0.25);
    var gy2 = height * (0.64 + 0.04 * Math.sin(t * 0.21) - cam.y * 0.25);
    var r2 = Math.max(width, height) * 0.42;
    var g2 = ctx.createRadialGradient(gx2, gy2, 0, gx2, gy2, r2);
    g2.addColorStop(0, rgba(theme.data, theme.isLight ? 0.055 : 0.085));
    g2.addColorStop(1, rgba(theme.data, 0));
    ctx.fillStyle = g2;
    ctx.fillRect(0, 0, width, height);
  }

  // ---------------------------------------------------------------------------
  // State & Frame Loop
  // ---------------------------------------------------------------------------
  function updateWeights(rate) {
    for (var i = 0; i < MODEL_KEYS.length; i++) {
      var k = MODEL_KEYS[i];
      var target;
      if (activeFocus) {
        target = (k === activeFocus) ? 1.42 : Math.max(0.32, REST_WEIGHTS[k] * 0.58);
      } else if (slideHint && k === slideHint) {
        target = Math.max(REST_WEIGHTS[k], 1.12);
      } else {
        target = REST_WEIGHTS[k];
      }
      weights[k] += (target - weights[k]) * rate;
    }
  }

  var elapsed = 0;
  var lastNow = 0;
  var rafId = null;
  var isVisible = true;

  function renderFrame(dt) {
    elapsed += dt;
    var lerpRate = reduceMotion ? 1 : Math.min(1, dt * 4.5);

    // Smooth camera parallax (mouse + gentle ambient drift + scroll — no jarring hover jumps)
    pointer.x += (pointer.tx - pointer.x) * lerpRate;
    pointer.y += (pointer.ty - pointer.y) * lerpRate;
    scrollShift.current += (scrollShift.target - scrollShift.current) * lerpRate;

    var driftX = reduceMotion ? 0 : Math.sin(elapsed * 0.21) * 0.055;
    var driftY = reduceMotion ? 0 : Math.cos(elapsed * 0.16) * 0.032;

    cam.x = pointer.x * 0.16 + driftX;
    cam.y = pointer.y * 0.10 + driftY + scrollShift.current * 0.16;
    cam.z = -0.04 + scrollShift.current * 0.12;

    updateWeights(reduceMotion ? 1 : Math.min(1, dt * 5.2));

    ctx.clearRect(0, 0, width, height);

    // Back-to-front immersive composition
    drawAtmosphere(elapsed);
    drawPerspectiveGrid(elapsed);
    drawDust(elapsed);
    drawGeo(elapsed, weights.geo);
    drawColumnar(elapsed, weights.columnar);
    drawSearch(elapsed, weights.search);
    drawVectors(elapsed, weights.vectors);
    drawTimeSeries(elapsed, weights.timeseries);
    drawGraph(elapsed, dt, weights.graphs);
    drawDocuments(elapsed, weights.documents);
  }

  function tick(now) {
    if (!isVisible || document.hidden) {
      rafId = null;
      return;
    }
    var dt = lastNow ? Math.min(0.05, (now - lastNow) / 1000) : 0.016;
    lastNow = now;
    renderFrame(dt);
    rafId = window.requestAnimationFrame(tick);
  }

  function start() {
    if (reduceMotion) {
      renderFrame(0);
      return;
    }
    if (!rafId && isVisible && !document.hidden) {
      lastNow = 0;
      rafId = window.requestAnimationFrame(tick);
    }
  }

  function stop() {
    if (rafId) {
      window.cancelAnimationFrame(rafId);
      rafId = null;
    }
  }

  // Pause when scrolled off-screen or tab hidden
  if (typeof IntersectionObserver !== "undefined" && hero) {
    new IntersectionObserver(function (entries) {
      isVisible = entries[0] && entries[0].isIntersecting;
      if (isVisible) start(); else stop();
    }, { threshold: 0.01 }).observe(hero);
  }

  document.addEventListener("visibilitychange", function () {
    if (document.hidden) stop(); else start();
  });

  var resizeTimer = null;
  window.addEventListener("resize", function () {
    clearTimeout(resizeTimer);
    resizeTimer = setTimeout(function () {
      resize();
      if (reduceMotion) renderFrame(0);
    }, 80);
  }, { passive: true });

  // Mark canvas active so CSS enables smooth entrance fade-in
  container.classList.add("is-immersive");
  start();
})();
