#!/bin/bash
cd "$(dirname "$0")"
exec ./target/release/botnex-filestore-bot >> bot-test.log 2>&1
