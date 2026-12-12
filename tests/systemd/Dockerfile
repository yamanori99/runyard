# The real-systemd test (cargo xtask systemd-test): Ubuntu 26.04 with systemd as PID 1, as on the
# runner hosts. curl is what runyard-master asks GitHub with; git, what the host's checkout is;
# iproute2, what runyard finds the host's subnets with.
FROM ubuntu:26.04
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      systemd systemd-sysv dbus procps util-linux iproute2 ca-certificates curl git \
 && apt-get clean && rm -rf /var/lib/apt/lists/*
STOPSIGNAL SIGRTMIN+3
CMD ["/lib/systemd/systemd"]
