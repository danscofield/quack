(function () {
  const parts = {
    firmware: {
      title: "UEFI firmware",
      body: "UEFI firmware. The README boot tree starts here, then quack-boot, the UEFI stub that loads the embedded kernel ELF and calls ExitBootServices.",
    },
    boot: {
      title: "quack-boot",
      body: "UEFI stub that loads the embedded kernel ELF and calls ExitBootServices. UEFI stub: memory map, ACPI, RNG seed, ExitBootServices.",
    },
    kernel: {
      title: "quack-kernel",
      body: "Kernel runtime: entry, exceptions, MMU, GICv3, ITS and IORT, timer, PSCI, ACPI, PCI, console, executor glue. MMU, GICv3 and ITS, timer, PSCI, ACPI/PCI, console, per-core executors.",
    },
    ena: {
      title: "quack-ena",
      body: "ENA driver over a Hal trait, with a software device model for host tests. ENA driver (admin queue, I/O queues, RSS, MSI-X).",
    },
    net: {
      title: "quack-net",
      body: "smoltcp wrapper, async UDP socket, and TCP listener and stream. smoltcp: Ethernet, ARP, IPv4, ICMP echo, UDP, TCP, DHCP.",
    },
    http3: {
      title: "quack-http3",
      body: "QUIC server and HTTP/3 to axum bridge. quiche QUIC server and HTTP/3 to axum bridge.",
    },
    https: {
      title: "quack-https",
      body: "TCP server: TLS (BoringSSL), HTTP/1.1 and HTTP/2 to axum through hyper, and the Alt-Svc header. TLS over TCP: HTTP/1.1 and HTTP/2 to axum, Alt-Svc (optional).",
    },
    modules: {
      title: "modules",
      body: "axum routers (quack-docs, quack-static, quack-stats, ...). The default image serves the documentation site at / and mounts the counters module at /_quack. The static content module remains available for other configs. quack-docs serves docs/site. quack-static is the static content module. quack-stats is the counters module (/_quack/stats).",
    },
  };

  const tree = document.querySelector(".arch-tree");
  const title = document.getElementById("arch-detail-title");
  const body = document.getElementById("arch-detail-body");
  if (!tree || !title || !body) return;

  const nodes = Array.prototype.slice.call(tree.querySelectorAll(".arch-node"));

  function select(id) {
    const part = parts[id];
    if (!part) return;
    nodes.forEach(function (node) {
      const on = node.getAttribute("data-part") === id;
      node.setAttribute("aria-selected", on ? "true" : "false");
      node.classList.toggle("is-selected", on);
    });
    title.textContent = part.title;
    body.textContent = part.body;
  }

  nodes.forEach(function (node) {
    node.addEventListener("click", function () {
      select(node.getAttribute("data-part"));
    });
    node.addEventListener("keydown", function (event) {
      const index = nodes.indexOf(node);
      if (event.key === "ArrowDown" || event.key === "ArrowRight") {
        event.preventDefault();
        nodes[(index + 1) % nodes.length].focus();
      } else if (event.key === "ArrowUp" || event.key === "ArrowLeft") {
        event.preventDefault();
        nodes[(index - 1 + nodes.length) % nodes.length].focus();
      } else if (event.key === "Home") {
        event.preventDefault();
        nodes[0].focus();
      } else if (event.key === "End") {
        event.preventDefault();
        nodes[nodes.length - 1].focus();
      }
    });
  });

  select("firmware");
})();
