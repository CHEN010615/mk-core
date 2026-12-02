#!/usr/bin/env bash
set -euo pipefail

version=${1:?Usage: android/verify-release.sh VERSION [LOCAL_MAVEN_DIRECTORY]}
expected_version=${version%%[-+]*}
adb="${ANDROID_HOME:?Set ANDROID_HOME to the Android SDK directory}/platform-tools/adb"
project="$(cd "$(dirname "$0")" && pwd)/consumer"
gradle_args=("--project-dir" "$project" "assembleDebug" "-PcoreFakeVersion=$version")
if [[ $# -eq 2 ]]; then
    gradle_args+=("-PlocalMavenDirectory=$(cd "$2" && pwd)")
fi

gradle "${gradle_args[@]}"
"$adb" install -r -t "$project/build/outputs/apk/debug/core-fake-consumer-debug.apk"
result=$("$adb" shell am instrument -w -r com.mineknowledge.core.consumer/.ReleaseProbe)
printf '%s\n' "$result"
printf '%s\n' "$result" | tr -d '\r' | grep -Fx "INSTRUMENTATION_RESULT: coreVersion=$expected_version" >/dev/null
printf '%s\n' "$result" | tr -d '\r' | grep -Fx "INSTRUMENTATION_CODE: -1" >/dev/null
