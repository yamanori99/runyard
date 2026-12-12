# The real-systemd test (cargo xtask systemd-test): Ubuntu 26.04 with systemd as PID 1, as on the
# runner hosts. curl is what the balancer asks GitHub with.
FROM ubuntu:26.04
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      systemd systemd-sysv dbus procps util-linux ca-certificates curl \
 && apt-get clean && rm -rf /var/lib/apt/lists/*
STOPSIGNAL SIGRTMIN+3
CMD ["/lib/systemd/systemd"]
