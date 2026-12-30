---
title: Job
sidebar_position: 35
---

# Job

# NAME

job - Manage jobs

## SYNOPSIS

**job** \[**-h**\|**--help**\] \<*subcommands*\>

## DESCRIPTION

Manage jobs

## OPTIONS

**-h**, **--help**  
Print help

# SUBCOMMANDS

job-list(1)  
List existing job

job-remove(1)  
Remove job by its name

job-inspect(1)  
Inspect a job by its name

[job-resize(1)](nanocl-job-resize.md)\
Change step limits without launching a new run

job-history(1)
List retained configuration revisions or inspect a revision

job-revert(1)
Restore a configuration revision without starting a run

job-runs(1)
List retained executions or inspect a run

job-logs(1)  
Show logs of a job

job-wait(1)  
Wait for a job to finish

job-start(1)  
Start a job

job-stop(1)
Stop the current Job execution

job-help(1)  
Print this message or the help of the given subcommand(s)
