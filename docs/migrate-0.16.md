# Moving a host from runyard before 0.16

Before 0.16, runyard used its old name, lab-runner, on a host. It kept its files in `/opt/lab-runner`, `/etc/lab-runner`, `/var/lib/lab-runner`, `/var/log/lab-runner` and `/srv/lab-runner`, its units were named `lab-runner-*`, and its settings were `LAB_RUNNER_*`. 0.16 uses `runyard` everywhere: `/opt/runyard`, `/etc/runyard/runyard.conf`, `/var/lib/runyard`, `/var/log/runyard`, `/srv/runyard`, units `runyard-*` and settings `RUNYARD_*`. The `lab-runner` command is gone.

0.16 does not take over an older installation. `runyard update --host` stops before it changes anything on such a host and points here. Instead, take the runners off, remove the old installation, and set the host up again. The runners are registered again under the same names. While this runs, jobs wait on GitHub, or go to GitHub-hosted runners where `CI_RUNS_ON` was deleted (`sync --apply` sets it again).

1. **With the runyard you have now** (before 0.16), remove every runner of the host, once they are idle (`status --host` shows them):

   ```
   runyard status --host <host>
   runyard remove --host <host> <owner>/<repo> --purge     # for each repository in the list
   ```

2. **Remove the old installation** on the host:

   ```
   ssh -t <host> 'sudo systemctl stop "lab-runner-*.timer" "lab-runner-*.service";
     sudo systemctl disable lab-runner-balance.service lab-runner-cleanup.timer lab-runner-clock.timer lab-runner-clock-boot.service lab-runner-os-update.timer lab-runner-recover.timer;
     sudo rm -rf /opt/lab-runner /etc/lab-runner /var/lib/lab-runner /var/log/lab-runner /srv/lab-runner
     sudo rm -f /etc/systemd/system/lab-runner-* /etc/systemd/system/runyard-runner@.service /etc/systemd/system/runyard*.slice
     sudo rm -f /usr/local/bin/lab-runner /usr/local/bin/runyard
     sudo rm -f /etc/apt/apt.conf.d/52lab-runner-unattended-upgrades /etc/needrestart/conf.d/lab-runner.conf
     sudo systemctl daemon-reload; sudo systemctl reset-failed'
   ```

   `systemctl stop` must come first and its errors must stay visible: `disable` takes no patterns, and a unit that is still running (the old balancer) keeps running after its files are deleted, with its own view of the seats. Check that nothing of the old name is left:

   ```
   ssh <host> 'systemctl list-units --all --no-pager "lab-runner*"'
   ```

   The list must be empty.

   The read tokens (`/etc/lab-runner/tokens`) go with it. Set them again with `runyard token set` after step 4 if you had any.

3. **Update runyard on your machine**, and remove the old command:

   ```
   git -C ~/runyard pull && cargo install --locked --path ~/runyard
   rm -f ~/.cargo/bin/lab-runner
   ```

4. **Set the host up and add its runners again** from your declaration file:

   ```
   runyard init --host <host>
   runyard sync --apply
   runyard doctor --host <host>
   ```

   Without a declaration file, use `runyard add --host <host> <owner>/<repo>` for each repository. Settings that are not in a declaration file (`runyard config set ...`) must be set again too.
