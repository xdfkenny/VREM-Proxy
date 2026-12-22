"""GQ-Proxy: a GlobalQuake-style SeedLink aggregation proxy.

Mimics the native seeder behaviour of server.globalquake.net:38000 by merging
the native upstream, international/national seedlink servers and the
RaspberryShake (AM) network into a single SeedLink endpoint on localhost,
plus a GQ-style detection / magnitude engine and live dashboard.
"""

__version__ = "1.1.0"
