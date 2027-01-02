---
title: Uninstall
sidebar_position: 84
---

# Uninstall

## SYNOPSIS

**nanocl uninstall** \[**--docker-host**\] \[**-t**\|**--template**\]
\[**--docker-desktop**\] \[**--json**\] \[**-h**\|**--help**\]

## DESCRIPTION

Uninstall components

When the template includes system.ndaemon, remove the managed ncproxy
and ncdns Cargoes through the daemon before removing the core. Other
workloads, rules, volumes, images and state directories are preserved.

If the daemon is unavailable, the core can be removed only when Docker
confirms that no managed plugin containers remain. Otherwise restore the
daemon and retry. For a stopped installation, nanocl install --minimal
starts the core without changing the plugins.

Missing containers are reported as unchanged. Redirected progress and
the final summary go to stderr.

## OPTIONS

**--docker-host** *\<DOCKER_HOST\>*\
Docker endpoint of the installation, normally
unix:///var/run/docker.sock

**-t**, **--template** *\<TEMPLATE\>*\
Read a local installer template instead of the template from the CLI
release

**--docker-desktop**\
Use Docker Desktop socket forwarding. The desktop-linux context enables
it automatically

**--json**\
Stream newline-delimited JSON to stdout. Records use schema_version 1
and operation uninstall, with state, item and final result events. The
statefile field identifies the supplied template

**-h**, **--help**\
Print help (see a summary with -h)
