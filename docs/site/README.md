# QUACK site

Static page that describes QUACK, shows the stack from the root README as a clickable diagram, and lists the recorded c7g.xlarge HTTP/3 results for the default build at 1, 16, and 64 connections, including p50 and p99 of total and first-byte latency, and throughput relative to the instance network maximum.

The default image serves this directory at `/` through the `quack-docs` module. Open `index.html` in a browser, or request `/` from a running image. The page does not fetch data over the network.
