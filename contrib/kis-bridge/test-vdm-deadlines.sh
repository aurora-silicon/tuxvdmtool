#!/bin/bash
# SPDX-License-Identifier: Apache-2.0
# Unit tests for kis-bridge vdm() deadline normalization, cleanup margin, and fail-fast handling.
set -euo pipefail

HERE=$(dirname "$(readlink -f "$0")")
SCRIPT=$HERE/kis-bridge

bash -n "$SCRIPT"

run_case() {
  local desc=$1 expect_rc=$2
  shift 2
  local tmp out rc=0
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' RETURN
  out="$tmp/calls.log"

  (
    export KIS_TEST_LOG="$out"
    export KIS_TEST_REBOOT_RC="${TEST_REBOOT_RC:-0}"
    export KIS_TEST_DEBUGUSB_RC="${TEST_DEBUGUSB_RC:-0}"
    export TUXVDMTOOL="fake-tuxvdmtool"
    eval "$(sed -e '/^\[ "\$(id -u)"/d' -e '/^cmd=/,$d' "$SCRIPT")"

    typec_port() { printf '%s/port0\n' "$tmp"; }
    partner_matches() { return 0; }
    debugusb_up() { return 0; }
    sleep() { :; }
    timeout() {
      printf '%s\n' "$*" >> "$KIS_TEST_LOG"
      case "$*" in
        *" reboot") return "$KIS_TEST_REBOOT_RC" ;;
        *" debugusb") return "$KIS_TEST_DEBUGUSB_RC" ;;
        *) return 0 ;;
      esac
    }

    vdm "USB-C 1" 0x1881
  ) >"$tmp/stdout" 2>"$tmp/stderr" || rc=$?

  if [ "$rc" -ne "$expect_rc" ]; then
    echo "FAIL [$desc]: expected rc=$expect_rc, got rc=$rc" >&2
    cat "$tmp/stderr" >&2
    exit 1
  fi

  local expected_line
  for expected_line in "$@"; do
    if [ "$expected_line" = "__NO_CALLS__" ]; then
      if [ -s "$out" ]; then
        echo "FAIL [$desc]: expected zero VDM calls, got:" >&2
        cat "$out" >&2
        exit 1
      fi
      continue
    fi
    if ! grep -Fxq "$expected_line" "$out"; then
      echo "FAIL [$desc]: missing expected call: $expected_line" >&2
      echo "Actual calls:" >&2
      cat "$out" >&2
      exit 1
    fi
  done
  echo "PASS [$desc]"
}

# 1. Default deadlines (12s reboot + 25s margin = 37s; 30s debugusb + 25s margin = 55s)
run_case "defaults" 0 \
  "37 fake-tuxvdmtool --connector USB-C 1 --deadline 12 reboot" \
  "55 fake-tuxvdmtool --connector USB-C 1 --deadline 30 debugusb"

# 2. Leading-zero padded values must be normalized as decimal (NOT octal!)
KIS_REBOOT_DEADLINE=0100 KIS_DEBUGUSB_DEADLINE=0040 KIS_CLEANUP_MARGIN=0025 \
  run_case "leading-zero decimal (0100/0040/0025)" 0 \
  "125 fake-tuxvdmtool --connector USB-C 1 --deadline 100 reboot" \
  "65 fake-tuxvdmtool --connector USB-C 1 --deadline 40 debugusb"

# 3. Leading-zero 08 / 09 (invalid in octal, valid in decimal)
KIS_REBOOT_DEADLINE=08 KIS_DEBUGUSB_DEADLINE=09 KIS_CLEANUP_MARGIN=020 \
  run_case "leading-zero 08/09/020" 0 \
  "28 fake-tuxvdmtool --connector USB-C 1 --deadline 8 reboot" \
  "29 fake-tuxvdmtool --connector USB-C 1 --deadline 9 debugusb"

# 4. Reject zero / too-small margin / non-numeric (zero VDM calls)
KIS_REBOOT_DEADLINE=000 run_case "reject zero reboot deadline" 1 __NO_CALLS__
KIS_DEBUGUSB_DEADLINE=0 run_case "reject zero debugusb deadline" 1 __NO_CALLS__
KIS_CLEANUP_MARGIN=019 run_case "reject margin < 20 (019)" 1 __NO_CALLS__
KIS_REBOOT_DEADLINE=12s run_case "reject non-numeric" 1 __NO_CALLS__

# 5. Reject out-of-range u32 / int64-overflow / sum-overflow inputs (zero VDM calls)
KIS_REBOOT_DEADLINE=12000000000 run_case "reject reboot > u32::MAX (12000000000)" 1 __NO_CALLS__
KIS_DEBUGUSB_DEADLINE=4294967296 run_case "reject debugusb > u32::MAX" 1 __NO_CALLS__
KIS_CLEANUP_MARGIN=9223372036854775807 run_case "reject margin near int64 max" 1 __NO_CALLS__
KIS_REBOOT_DEADLINE=4294967295 KIS_CLEANUP_MARGIN=25 run_case "reject reboot+margin > u32::MAX" 1 __NO_CALLS__
KIS_DEBUGUSB_DEADLINE=4294967280 KIS_CLEANUP_MARGIN=20 run_case "reject debugusb+margin > u32::MAX" 1 __NO_CALLS__

# 6. Fail fast on exit 46 (StuckInDbma) and exit 124 (outer timeout)
TEST_REBOOT_RC=46 run_case "abort on reboot exit 46" 1
TEST_REBOOT_RC=124 run_case "abort on reboot exit 124" 1
TEST_DEBUGUSB_RC=46 run_case "abort on debugusb exit 46" 1
TEST_DEBUGUSB_RC=124 run_case "abort on debugusb exit 124" 1

echo "ALL kis-bridge VDM deadline tests passed."
