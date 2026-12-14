# The real-systemd test (cargo xtask systemd-test): Ubuntu 26.04 with systemd as PID 1, as on the
# runner hosts. curl is what runyard-master asks GitHub with; git, what the host's checkout is;
# iproute2 and nftables, what runyard finds the host's subnets and builds job-network isolated with; sudo, what the operator's commands run
# under; python3, openssh-client and systemd-timesyncd, what an Ubuntu Server host has and the
# bootstrap of older releases uses (cargo xtask skew-test).
FROM ubuntu:26.04
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      systemd systemd-sysv dbus procps util-linux iproute2 ca-certificates curl git sudo python3 openssh-client systemd-timesyncd iputils-tracepath nftables systemd-resolved \
 && apt-get clean && rm -rf /var/lib/apt/lists/*
STOPSIGNAL SIGRTMIN+3
CMD ["/lib/systemd/systemd"]
