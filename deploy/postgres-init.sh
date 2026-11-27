#!/bin/sh
# First-boot init for harness-postgres: create the non-superuser app role.
set -eu
psql -v ON_ERROR_STOP=1 -U postgres -v app_password="'${HARNESS_DB_PASSWORD}'" -f /harness-init.sql
