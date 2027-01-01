window.QUACK_BENCH = {
  "source": "bench/2026-12-31-c7g-zero-copy",
  "cells": [
    {
      "size": "1k",
      "sizeLabel": "1 KiB",
      "bytes": 1024,
      "conns": 1,
      "builds": {
        "main": {
          "requestsPerSec": 3672.69420921756,
          "p50Ms": 0.260772,
          "p99Ms": 0.31251199999999996,
          "successRate": 1.0,
          "status200": 73460,
          "deadlineAborts": 1,
          "sizePerSec": 3760787.6751982803,
          "durationSec": 20.001937492
        },
        "buffered": {
          "requestsPerSec": 9401.136457367793,
          "p50Ms": 0.103105,
          "p99Ms": 0.146774,
          "successRate": 1.0,
          "status200": 188042,
          "deadlineAborts": 1,
          "sizePerSec": 9626712.53786393,
          "durationSec": 20.002156213
        },
        "direct": {
          "requestsPerSec": 4059.1582798576737,
          "p50Ms": 0.242055,
          "p99Ms": 0.28561800000000004,
          "successRate": 1.0,
          "status200": 81192,
          "deadlineAborts": 1,
          "sizePerSec": 4156526.884775795,
          "durationSec": 20.002422769
        }
      }
    },
    {
      "size": "1k",
      "sizeLabel": "1 KiB",
      "bytes": 1024,
      "conns": 16,
      "builds": {
        "main": {
          "requestsPerSec": 30478.692614036183,
          "p50Ms": 0.484199,
          "p99Ms": 0.9686640000000001,
          "successRate": 1.0,
          "status200": 609711,
          "deadlineAborts": 16,
          "sizePerSec": 31209362.242534995,
          "durationSec": 20.005024747
        },
        "buffered": {
          "requestsPerSec": 31324.198675086336,
          "p50Ms": 0.5102340000000001,
          "p99Ms": 0.983861,
          "successRate": 1.0,
          "status200": 626588,
          "deadlineAborts": 16,
          "sizePerSec": 32075160.400206827,
          "durationSec": 20.00383175
        },
        "direct": {
          "requestsPerSec": 33673.81187695821,
          "p50Ms": 0.484565,
          "p99Ms": 0.739921,
          "successRate": 1.0,
          "status200": 673584,
          "deadlineAborts": 15,
          "sizePerSec": 34481215.50197211,
          "durationSec": 20.003645636
        }
      }
    },
    {
      "size": "1k",
      "sizeLabel": "1 KiB",
      "bytes": 1024,
      "conns": 64,
      "builds": {
        "main": {
          "requestsPerSec": 32334.15519999486,
          "p50Ms": 1.5817970000000001,
          "p99Ms": 5.8683119999999995,
          "successRate": 1.0,
          "status200": 646750,
          "deadlineAborts": 64,
          "sizePerSec": 33106898.787922025,
          "durationSec": 20.004048227
        },
        "buffered": {
          "requestsPerSec": 32775.28725120824,
          "p50Ms": 1.456555,
          "p99Ms": 3.507787,
          "successRate": 1.0,
          "status200": 655570,
          "deadlineAborts": 64,
          "sizePerSec": 33558617.98624412,
          "durationSec": 20.003913161
        },
        "direct": {
          "requestsPerSec": 37245.50405157568,
          "p50Ms": 1.128315,
          "p99Ms": 5.523091,
          "successRate": 1.0,
          "status200": 745038,
          "deadlineAborts": 64,
          "sizePerSec": 38136120.19283227,
          "durationSec": 20.005152809
        }
      }
    },
    {
      "size": "64k",
      "sizeLabel": "64 KiB",
      "bytes": 65536,
      "conns": 1,
      "builds": {
        "main": {
          "requestsPerSec": 2016.987685825227,
          "p50Ms": 0.488215,
          "p99Ms": 0.541582,
          "successRate": 1.0,
          "status200": 40343,
          "deadlineAborts": 1,
          "sizePerSec": 132182028.52313156,
          "durationSec": 20.00210526
        },
        "buffered": {
          "requestsPerSec": 3114.09935830834,
          "p50Ms": 0.308672,
          "p99Ms": 0.477465,
          "successRate": 1.0,
          "status200": 62287,
          "deadlineAborts": 1,
          "sizePerSec": 204082339.062414,
          "durationSec": 20.001930842
        },
        "direct": {
          "requestsPerSec": 2383.3737958158877,
          "p50Ms": 0.414909,
          "p99Ms": 0.47232399999999997,
          "successRate": 1.0,
          "status200": 47672,
          "deadlineAborts": 1,
          "sizePerSec": 156193508.6622875,
          "durationSec": 20.002317758
        }
      }
    },
    {
      "size": "64k",
      "sizeLabel": "64 KiB",
      "bytes": 65536,
      "conns": 16,
      "builds": {
        "main": {
          "requestsPerSec": 8105.665403613897,
          "p50Ms": 1.431804,
          "p99Ms": 4.321140000000001,
          "successRate": 1.0,
          "status200": 162138,
          "deadlineAborts": 15,
          "sizePerSec": 531163747.9227022,
          "durationSec": 20.004896813
        },
        "buffered": {
          "requestsPerSec": 14675.654673976955,
          "p50Ms": 1.131481,
          "p99Ms": 1.651589,
          "successRate": 1.0,
          "status200": 293560,
          "deadlineAborts": 14,
          "sizePerSec": 961737839.0312818,
          "durationSec": 20.004150174
        },
        "direct": {
          "requestsPerSec": 16097.02525788457,
          "p50Ms": 0.862273,
          "p99Ms": 1.833552,
          "successRate": 1.0,
          "status200": 321986,
          "deadlineAborts": 15,
          "sizePerSec": 1054885504.5349879,
          "durationSec": 20.003758138
        }
      }
    },
    {
      "size": "64k",
      "sizeLabel": "64 KiB",
      "bytes": 65536,
      "conns": 64,
      "builds": {
        "main": {
          "requestsPerSec": 8098.305977943363,
          "p50Ms": 4.656578,
          "p99Ms": 49.220755,
          "successRate": 1.0,
          "status200": 161971,
          "deadlineAborts": 64,
          "sizePerSec": 530520954.5196029,
          "durationSec": 20.008505537
        },
        "buffered": {
          "requestsPerSec": 14913.881618004749,
          "p50Ms": 3.387325,
          "p99Ms": 36.223821,
          "successRate": 1.0,
          "status200": 298347,
          "deadlineAborts": 64,
          "sizePerSec": 977186524.2447385,
          "durationSec": 20.008942517
        },
        "direct": {
          "requestsPerSec": 16840.43524012583,
          "p50Ms": 3.703889,
          "p99Ms": 6.456978,
          "successRate": 1.0,
          "status200": 336855,
          "deadlineAborts": 62,
          "sizePerSec": 1103451667.599099,
          "durationSec": 20.006430665
        }
      }
    },
    {
      "size": "1m",
      "sizeLabel": "1 MiB",
      "bytes": 1048576,
      "conns": 1,
      "builds": {
        "main": {
          "requestsPerSec": 325.19396421831544,
          "p50Ms": 2.985449,
          "p99Ms": 3.499888,
          "successRate": 1.0,
          "status200": 6504,
          "deadlineAborts": 1,
          "sizePerSec": 340938166.45689386,
          "durationSec": 20.003446299
        },
        "buffered": {
          "requestsPerSec": 531.0304341103798,
          "p50Ms": 1.7992080000000001,
          "p99Ms": 2.3230540000000004,
          "successRate": 1.0,
          "status200": 10621,
          "deadlineAborts": 1,
          "sizePerSec": 556773346.5450879,
          "durationSec": 20.002620034
        },
        "direct": {
          "requestsPerSec": 499.430784212246,
          "p50Ms": 1.943705,
          "p99Ms": 2.5385619999999998,
          "successRate": 1.0,
          "status200": 9989,
          "deadlineAborts": 1,
          "sizePerSec": 523638712.45120656,
          "durationSec": 20.002771787
        }
      }
    },
    {
      "size": "1m",
      "sizeLabel": "1 MiB",
      "bytes": 1048576,
      "conns": 16,
      "builds": {
        "main": {
          "requestsPerSec": 642.650239543326,
          "p50Ms": 16.075941,
          "p99Ms": 157.103098,
          "successRate": 1.0,
          "status200": 12842,
          "deadlineAborts": 16,
          "sizePerSec": 673029082.6687224,
          "durationSec": 20.007772827
        },
        "buffered": {
          "requestsPerSec": 1360.3632854807897,
          "p50Ms": 11.077728,
          "p99Ms": 25.068356,
          "successRate": 1.0,
          "status200": 27197,
          "deadlineAborts": 16,
          "sizePerSec": 1425605608.4000356,
          "durationSec": 20.004215264
        },
        "direct": {
          "requestsPerSec": 1364.3246006014576,
          "p50Ms": 10.566024,
          "p99Ms": 29.048958,
          "successRate": 1.0,
          "status200": 27277,
          "deadlineAborts": 16,
          "sizePerSec": 1429759371.6257749,
          "durationSec": 20.004770117
        }
      }
    },
    {
      "size": "1m",
      "sizeLabel": "1 MiB",
      "bytes": 1048576,
      "conns": 64,
      "builds": {
        "main": {
          "requestsPerSec": 641.3090489740111,
          "p50Ms": 35.97557,
          "p99Ms": 876.975553,
          "successRate": 1.0,
          "status200": 12770,
          "deadlineAborts": 63,
          "sizePerSec": 669160018.0466875,
          "durationSec": 20.010632971
        },
        "buffered": {
          "requestsPerSec": 1349.3483041369645,
          "p50Ms": 45.275917,
          "p99Ms": 88.40229500000001,
          "successRate": 1.0,
          "status200": 26934,
          "deadlineAborts": 63,
          "sizePerSec": 1411592460.5830207,
          "durationSec": 20.007436121
        },
        "direct": {
          "requestsPerSec": 1347.9856721139915,
          "p50Ms": 44.545403,
          "p99Ms": 99.36199699999999,
          "successRate": 1.0,
          "status200": 26905,
          "deadlineAborts": 64,
          "sizePerSec": 1410111136.3424144,
          "durationSec": 20.006889211
        }
      }
    }
  ],
  "byteCounters": [
    {
      "build": "main",
      "size": "1k",
      "sizeLabel": "1 KiB",
      "delta": {
        "net_tx_stalled": 0
      }
    },
    {
      "build": "main",
      "size": "64k",
      "sizeLabel": "64 KiB",
      "delta": {
        "net_tx_stalled": 0
      }
    },
    {
      "build": "main",
      "size": "1m",
      "sizeLabel": "1 MiB",
      "delta": {
        "net_tx_stalled": 42804
      }
    },
    {
      "build": "buffered",
      "size": "1k",
      "sizeLabel": "1 KiB",
      "delta": {
        "net_udp_rx_direct_bytes": 0,
        "net_udp_rx_buffered_bytes": 173241756,
        "net_udp_tx_direct_bytes": 0,
        "net_udp_tx_buffered_bytes": 1691739745,
        "net_tx_stalled": 0,
        "net_udp_rx_direct": 0,
        "net_udp_tx_direct": 0
      },
      "rxDirectPct": 0.0,
      "txDirectPct": 0.0,
      "rxCopies": 2.0,
      "txCopies": 2.0,
      "copies": 2.0
    },
    {
      "build": "buffered",
      "size": "64k",
      "sizeLabel": "64 KiB",
      "delta": {
        "net_udp_rx_direct_bytes": 0,
        "net_udp_rx_buffered_bytes": 129622186,
        "net_udp_tx_direct_bytes": 0,
        "net_udp_tx_buffered_bytes": 44105900068,
        "net_tx_stalled": 0,
        "net_udp_rx_direct": 0,
        "net_udp_tx_direct": 0
      },
      "rxDirectPct": 0.0,
      "txDirectPct": 0.0,
      "rxCopies": 2.0,
      "txCopies": 2.0,
      "copies": 2.0
    },
    {
      "build": "buffered",
      "size": "1m",
      "sizeLabel": "1 MiB",
      "delta": {
        "net_udp_rx_direct_bytes": 0,
        "net_udp_rx_buffered_bytes": 133870894,
        "net_udp_tx_direct_bytes": 0,
        "net_udp_tx_buffered_bytes": 70471077206,
        "net_tx_stalled": 10649,
        "net_udp_rx_direct": 0,
        "net_udp_tx_direct": 0
      },
      "rxDirectPct": 0.0,
      "txDirectPct": 0.0,
      "rxCopies": 2.0,
      "txCopies": 2.0,
      "copies": 2.0
    },
    {
      "build": "direct",
      "size": "1k",
      "sizeLabel": "1 KiB",
      "delta": {
        "net_udp_rx_direct_bytes": 176464640,
        "net_udp_rx_buffered_bytes": 377800,
        "net_udp_tx_direct_bytes": 1725985659,
        "net_udp_tx_buffered_bytes": 3600,
        "net_tx_stalled": 0,
        "net_udp_rx_direct": 1615023,
        "net_udp_tx_direct": 3000623
      },
      "rxDirectPct": 99.78636349962147,
      "txDirectPct": 99.99979142396273,
      "rxCopies": 0.004272730007570581,
      "txCopies": 4.1715207452516365e-06,
      "copies": 0.0004008762311458634
    },
    {
      "build": "direct",
      "size": "64k",
      "sizeLabel": "64 KiB",
      "delta": {
        "net_udp_rx_direct_bytes": 131863823,
        "net_udp_rx_buffered_bytes": 372412,
        "net_udp_tx_direct_bytes": 47630314575,
        "net_udp_tx_buffered_bytes": 3600,
        "net_tx_stalled": 0,
        "net_udp_rx_direct": 2006097,
        "net_udp_tx_direct": 36036090
      },
      "rxDirectPct": 99.71837371201623,
      "txDirectPct": 99.99999244178889,
      "rxCopies": 0.005632525759675478,
      "txCopies": 1.5116422219868995e-07,
      "copies": 1.5745054034265586e-05
    },
    {
      "build": "direct",
      "size": "1m",
      "sizeLabel": "1 MiB",
      "delta": {
        "net_udp_rx_direct_bytes": 125548696,
        "net_udp_rx_buffered_bytes": 2112835,
        "net_udp_tx_direct_bytes": 68550460509,
        "net_udp_tx_buffered_bytes": 1241779061,
        "net_tx_stalled": 47464,
        "net_udp_rx_direct": 2106580,
        "net_udp_tx_direct": 51433064
      },
      "rxDirectPct": 98.34497128191263,
      "txDirectPct": 98.22074908521238,
      "rxCopies": 0.03310057436174724,
      "txCopies": 0.03558501829575262,
      "copies": 0.0355804821349271
    }
  ]
};
