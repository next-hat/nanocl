---
title: Install
sidebar_position: 28
---

# Install

# NAME

install - Install components

## SYNOPSIS

**install** \[**--docker-host**\] \[**--docker-desktop**\]
\[**--state-dir**\] \[**--conf-dir**\] \[**--gateway**\]
\[**--advertise-addr**\] \[**--daemon-hosts**\] \[**--group**\]
\[**--hostname**\] \[**-t**\|**--template**\]
\[**--plugins** *NAME*... \| **--minimal**\] \[**-y**\|**--yes**\]
\[**-p**\|**--force-pull**\] \[**-f **\] \[**--json**\]
\[**-h**\|**--help**\]

## DESCRIPTION

Docker starts `nanocld` and, on Docker Desktop, `ncvpnkit`. Once the
daemon is ready, it applies the selected plugins as Cargoes in the
`system` namespace. The installer uses the bootstrap socket independently
of the selected CLI context.

An interactive install preselects the recommended proxy and DNS plugins.
Use Space to toggle a selection and Enter to confirm. Without an interactive
terminal or with **--json**, the recommended plugins are selected automatically.
An explicit selection always takes precedence.

```sh
nanocl install --minimal
nanocl install --plugins ncproxy
nanocl install --plugins ncproxy ncdns
```

Running the command again reuses the core containers and applies only the
selected plugins. Omitting a previously installed plugin leaves it in place.
The installer uses the running daemon's state directory for plugin data.
For a remote Docker host, use **--minimal** to bootstrap the core alone.
Run plugin installation where the matching daemon socket is accessible.

From a source checkout, use the local template to try unpublished changes.
The plugin Statefiles can also be applied independently to an existing daemon.

```sh
nanocl install -t installer.yml --plugins ncproxy ncdns
nanocl state apply -s bin/ncproxy/Statefile.yml -- --nightly
```

For standalone Statefile commands, omit `--nightly` for stable images and
pass `--docker_desktop` after `--` for Docker Desktop mounts.

Show per-cargo progress, image download progress, and a counted operation
summary with elapsed times, using the same display as `nanocl state apply`.
When output is redirected, print completed items and the summary to stderr.

## OPTIONS

**--docker-host** *\<DOCKER_HOST\>*  
The docker host to install nanocl default is unix:///var/run/docker.sock

**--docker-desktop**  
Specify if the docker host is docker desktop detected if docker context
is desktop-linux

**--state-dir** *\<STATE_DIR\>*  
The state directory to store the state of the nanocl daemon default is
/var/lib/nanocl

**--conf-dir** *\<CONF_DIR\>*  
The configuration directory to store the configuration of the nanocl
daemon default is /etc/nanocl

**--gateway** *\<GATEWAY\>*  
The gateway address to use for the nanocl daemon default is detected

**--advertise-addr** *\<ADVERTISE_ADDR\>*  
The hosts to use for the nanocl daemon default is detected

**--daemon-hosts** *\<DAEMON_HOSTS\>*  
The hosts to use for the nanocl daemon default is detected

**--group** *\<GROUP\>*  
The group to use for the nanocl daemon default is nanocl

**--hostname** *\<HOSTNAME\>*  
The hostname to use for the nanocl daemon default is detected

**-t**, **--template** *\<TEMPLATE\>*  
Read a local installer template. With `-t installer.yml`, the plugin files
are `bin/ncproxy/Statefile.yml` and `bin/ncdns/Statefile.yml` relative to the
template directory. Only selected files are read. Without **-t**, the
installer and plugin Statefiles come from the same CLI release.
Legacy templates with inline controllers retain direct Docker installation
and cannot be combined with **--plugins** or **--minimal**.

**--plugins** *NAME*...

Install the named plugins without prompting. Available names are `ncproxy`
for HTTP, HTTPS and stream routing and `ncdns` for DNS.

**--minimal**

Install the core services without applying any plugins.

**-y**, **--yes**

Accept the recommended selection without prompting.

**-p**, **--force-pull**  
Pull the core and selected plugin images again. Existing core containers
are reused.

**-f**  
Attach to the container logs after installation

**--json**

Emit newline-delimited JSON (NDJSON) to stdout for tools and dashboards.
Records use `schema_version: 1` and `operation: "install"`, with `state`,
`item`, `image`, and final `result` events matching Statefile apply output.
The `statefile` field contains the template when **--template** is supplied.
Cannot be combined with **-f**.

**-h**, **--help**  
Print help
