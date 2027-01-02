---
title: Install
sidebar_position: 28
---

# Install

## SYNOPSIS

**nanocl install** \[**--docker-host**\] \[**--docker-desktop**\]
\[**--state-dir**\] \[**--conf-dir**\] \[**--gateway**\]
\[**--advertise-addr**\] \[**--daemon-hosts**\] \[**--group**\]
\[**--hostname**\] \[**-t**\|**--template**\] \[**--plugins**\]
\[**--minimal**\] \[**-y**\|**--yes**\] \[**-p**\|**--force-pull**\]
\[**-f** \] \[**--json**\] \[**-h**\|**--help**\]

## DESCRIPTION

Install components

Run nanocl install on the Docker host. Docker starts nanocld and, on
Docker Desktop, ncvpnkit. The installer uses the local daemon socket
independently of the selected CLI context. Remote Docker endpoints are
unsupported, including with --minimal.

The prompt preselects ncproxy and ncdns. Press Space to toggle a plugin
and Enter to confirm. Without an interactive terminal or with --json,
the recommended plugins are selected automatically. An explicit
selection takes precedence.

Run nanocl install --minimal for the core alone. Add the proxy with
nanocl install --plugins ncproxy or both controllers with nanocl install
--plugins ncproxy ncdns.

The daemon manages each plugin as a Cargo in the system namespace.
Repeating the command reuses the core containers and the state directory
of the running daemon. Omitted plugins stay in place.

From a source checkout, run nanocl install -t installer.yml --plugins
ncproxy ncdns. To apply a plugin independently, run nanocl state apply
-s bin/ncproxy/Statefile.yml -- --nightly. Omit --nightly for stable
images and pass --docker_desktop after -- for Docker Desktop mounts.

Progress includes image downloads, each Cargo and a final summary.
Redirected progress goes to stderr.

## OPTIONS

**--docker-host** *\<DOCKER_HOST\>*\
Local Docker socket, for example unix:///var/run/docker.sock

**--docker-desktop**\
Use Docker Desktop socket forwarding. The desktop-linux context enables
it automatically

**--state-dir** *\<STATE_DIR\>*\
The state directory to store the state of the nanocl daemon default is
/var/lib/nanocl

**--conf-dir** *\<CONF_DIR\>*\
The configuration directory to store the configuration of the nanocl
daemon default is /etc/nanocl

**--gateway** *\<GATEWAY\>*\
The gateway address to use for the nanocl daemon default is detected

**--advertise-addr** *\<ADVERTISE_ADDR\>*\
The hosts to use for the nanocl daemon default is detected

**--daemon-hosts** *\<DAEMON_HOSTS\>*\
The hosts to use for the nanocl daemon default is detected

**--group** *\<GROUP\>*\
The group to use for the nanocl daemon default is nanocl

**--hostname** *\<HOSTNAME\>*\
The hostname to use for the nanocl daemon default is detected

**-t**, **--template** *\<TEMPLATE\>*\
Read a local installer template. Resolve bin/ncproxy/Statefile.yml and
bin/ncdns/Statefile.yml relative to its directory for selected plugins.
By default, fetch the installer and plugins from the same CLI release

**--plugins** *\<NAME\>...*\
Install only the named plugins alongside the core services without
prompting

*Possible values:*

- ncproxy: HTTP, HTTPS and stream proxy

- ncdns: DNS server

**--minimal**\
Install only the core services, leaving existing plugins untouched

**-y**, **--yes**\
Accept the recommended plugins without prompting

**-p**, **--force-pull**\
Pull the core and selected plugin images again. Reuse existing core
containers

**-f**\
Attach to the container logs after installation

**--json**\
Stream newline-delimited JSON to stdout. Records use schema_version 1
and operation install, with state, item, image and final result events.
The statefile field identifies the supplied template. Conflicts with -f

**-h**, **--help**\
Print help (see a summary with -h)
