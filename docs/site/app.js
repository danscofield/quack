(function () {
  const data = window.QUACK_BENCH;
  if (!data) return;

  const builds = [
    { id: "main", label: "main", color: "#3c4c63" },
    { id: "buffered", label: "buffered", color: "#9a5332" },
    { id: "direct", label: "direct", color: "#1d6848" },
  ];

  const fmtRps = (n) =>
    n.toLocaleString("en-US", { minimumFractionDigits: 3, maximumFractionDigits: 3 });
  const fmtMs = (n) =>
    n.toLocaleString("en-US", { minimumFractionDigits: 6, maximumFractionDigits: 6 });
  const fmtBytes = (n) => n.toLocaleString("en-US");
  const fmtPct = (n) =>
    n.toLocaleString("en-US", { minimumFractionDigits: 4, maximumFractionDigits: 4 }) + "%";
  const fmtCopy = (n) =>
    n.toLocaleString("en-US", { minimumFractionDigits: 4, maximumFractionDigits: 4 });
  const fmtGBs = (n) => (n / 1e9).toLocaleString("en-US", {
    minimumFractionDigits: 6,
    maximumFractionDigits: 6,
  });

  function cell(size, conns) {
    return data.cells.find((c) => c.size === size && c.conns === conns);
  }

  function renderResults() {
    const body = document.getElementById("results-body");
    const tput = document.getElementById("throughput-body");
    data.cells.forEach((row) => {
      const tr = document.createElement("tr");
      tr.innerHTML =
        "<td>" + row.sizeLabel + "</td>" +
        "<td>" + row.conns + "</td>" +
        builds.map((b) => {
          const v = row.builds[b.id];
          return (
            '<td class="num" data-build="' + b.id + '" data-size="' + row.size +
            '" data-conns="' + row.conns + '" data-rps="' + v.requestsPerSec +
            '" data-p99="' + v.p99Ms + '">' +
            fmtRps(v.requestsPerSec) + " / " + fmtMs(v.p99Ms) +
            "</td>"
          );
        }).join("");
      body.appendChild(tr);

      const tr2 = document.createElement("tr");
      tr2.innerHTML =
        "<td>" + row.sizeLabel + "</td>" +
        "<td>" + row.conns + "</td>" +
        builds.map((b) => {
          const v = row.builds[b.id];
          return (
            '<td class="num">' + fmtGBs(v.sizePerSec) + "</td>"
          );
        }).join("");
      tput.appendChild(tr2);
    });
  }

  function renderSingle() {
    const body = document.getElementById("single-body");
    ["1k", "64k", "1m"].forEach((size) => {
      const row = cell(size, 1);
      builds.forEach((b) => {
        const v = row.builds[b.id];
        const tr = document.createElement("tr");
        tr.innerHTML =
          "<td>" + row.sizeLabel + "</td>" +
          "<td>" + b.label + "</td>" +
          '<td class="num">' + fmtRps(v.requestsPerSec) + "</td>" +
          '<td class="num">' + fmtMs(v.p50Ms) + "</td>" +
          '<td class="num">' + fmtMs(v.p99Ms) + "</td>";
        body.appendChild(tr);
      });
    });
  }

  function renderBytes() {
    const body = document.getElementById("bytes-body");
    const raw = document.getElementById("bytes-raw-body");
    data.byteCounters.forEach((row) => {
      const tr = document.createElement("tr");
      const d = row.delta;
      if (row.build === "main") {
        tr.innerHTML =
          "<td>main</td><td>" + row.sizeLabel + "</td>" +
          '<td colspan="3" class="muted">no byte counters</td>' +
          '<td class="num">' + fmtBytes(d.net_tx_stalled || 0) + "</td>";
      } else {
        tr.innerHTML =
          "<td>" + row.build + "</td>" +
          "<td>" + row.sizeLabel + "</td>" +
          '<td class="num">' + fmtPct(row.rxDirectPct) + "</td>" +
          '<td class="num">' + fmtPct(row.txDirectPct) + "</td>" +
          '<td class="num">' + fmtCopy(row.copies) + "</td>" +
          '<td class="num">' + fmtBytes(d.net_tx_stalled) + "</td>";
      }
      body.appendChild(tr);

      const trRaw = document.createElement("tr");
      if (row.build === "main") {
        trRaw.innerHTML =
          "<td>main</td><td>" + row.sizeLabel + "</td>" +
          '<td colspan="4" class="muted">no byte counters</td>';
      } else {
        trRaw.innerHTML =
          "<td>" + row.build + "</td>" +
          "<td>" + row.sizeLabel + "</td>" +
          '<td class="num">' + fmtBytes(d.net_udp_rx_direct_bytes) + "</td>" +
          '<td class="num">' + fmtBytes(d.net_udp_rx_buffered_bytes) + "</td>" +
          '<td class="num">' + fmtBytes(d.net_udp_tx_direct_bytes) + "</td>" +
          '<td class="num">' + fmtBytes(d.net_udp_tx_buffered_bytes) + "</td>";
      }
      raw.appendChild(trRaw);
    });
  }

  function niceMax(n) {
    if (n <= 0) return 1;
    const exp = Math.pow(10, Math.floor(Math.log10(n)));
    const m = n / exp;
    const step = m <= 1 ? 1 : m <= 2 ? 2 : m <= 5 ? 5 : 10;
    return step * exp;
  }

  function chart(el, size, metric, title, unit, logScale) {
    const rows = data.cells.filter((c) => c.size === size);
    const values = [];
    rows.forEach((r) => builds.forEach((b) => values.push(r.builds[b.id][metric])));
    const maxLin = niceMax(Math.max.apply(null, values) * 1.08);
    const minV = Math.min.apply(null, values);
    const maxV = Math.max.apply(null, values);
    const logMin = Math.pow(10, Math.floor(Math.log10(minV)));
    const logMax = Math.pow(10, Math.ceil(Math.log10(maxV * 1.05)));
    const W = 720;
    const H = 280;
    const pad = { l: 78, r: 12, t: 16, b: 42 };
    const innerW = W - pad.l - pad.r;
    const innerH = H - pad.t - pad.b;
    const groupW = innerW / rows.length;
    const barW = Math.min(28, groupW / 5);

    function yOf(v) {
      if (!logScale) return pad.t + innerH - (v / maxLin) * innerH;
      const t = (Math.log10(v) - Math.log10(logMin)) / (Math.log10(logMax) - Math.log10(logMin));
      return pad.t + innerH - t * innerH;
    }

    let svg = '<svg viewBox="0 0 ' + W + " " + H + '" role="img" aria-label="' + title + '">';
    const tickVals = [];
    if (logScale) {
      for (let p = Math.log10(logMin); p <= Math.log10(logMax) + 1e-9; p++) tickVals.push(Math.pow(10, p));
    } else {
      for (let i = 0; i <= 4; i++) tickVals.push((maxLin * i) / 4);
    }
    tickVals.forEach((val) => {
      const y = yOf(val === 0 && logScale ? logMin : val);
      const label = logScale
        ? (val >= 10 ? String(val) : String(val))
        : (metric === "requestsPerSec" ? Math.round(val).toLocaleString("en-US") : val.toFixed(val >= 10 ? 0 : 2));
      const yLine = logScale ? yOf(val) : yOf(val);
      svg +=
        '<line x1="' + pad.l + '" x2="' + (W - pad.r) + '" y1="' + yLine + '" y2="' + yLine +
        '" stroke="#e4dccb" />';
      svg +=
        '<text x="' + (pad.l - 8) + '" y="' + (yLine + 4) +
        '" text-anchor="end" font-size="11" fill="#5e574c" font-family="ui-monospace, monospace">' +
        label +
        "</text>";
    });
    rows.forEach((row, gi) => {
      const gx = pad.l + gi * groupW + groupW / 2;
      builds.forEach((b, bi) => {
        const v = row.builds[b.id][metric];
        const y = yOf(v);
        const h = pad.t + innerH - y;
        const x = gx - (barW * 1.5 + 6) + bi * (barW + 6);
        svg +=
          '<rect x="' + x + '" y="' + y + '" width="' + barW + '" height="' + h +
          '" fill="' + b.color + '"><title>' + b.label + " · " + row.conns +
          " conn · " + (metric === "requestsPerSec" ? fmtRps(v) + " req/s" : fmtMs(v) + " ms") +
          "</title></rect>";
      });
      svg +=
        '<text x="' + gx + '" y="' + (H - 16) +
        '" text-anchor="middle" font-size="12" fill="#1b1814">' +
        row.conns + (row.conns === 1 ? " connection" : " connections") +
        "</text>";
    });
    svg +=
      '<text x="14" y="' + (pad.t + innerH / 2) +
      '" transform="rotate(-90 14 ' + (pad.t + innerH / 2) +
      ')" text-anchor="middle" font-size="11" fill="#5e574c">' + unit + "</text>";
    svg += "</svg>";
    el.innerHTML = "<h3>" + title + "</h3>" + svg +
      '<p class="legend"><span><i class="swatch main"></i>main</span>' +
      '<span><i class="swatch buffered"></i>buffered</span>' +
      '<span><i class="swatch direct"></i>direct</span></p>';
  }

  function renderCharts() {
    const host = document.getElementById("charts");
    [
      ["1k", "1 KiB"],
      ["64k", "64 KiB"],
      ["1m", "1 MiB"],
    ].forEach(([size, label]) => {
      const rps = document.createElement("div");
      rps.className = "chart";
      host.appendChild(rps);
      chart(rps, size, "requestsPerSec", label + " requests per second", "requests/s");
      const p99 = document.createElement("div");
      p99.className = "chart";
      host.appendChild(p99);
      chart(p99, size, "p99Ms", label + " p99 latency (log scale)", "p99 ms", true);
    });
  }

  renderResults();
  renderSingle();
  renderBytes();
  renderCharts();
})();
