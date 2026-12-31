#!/bin/sh
set -eu
root=$(dirname "$0")
mode=$(cat "$root/mode")
case "$*" in
    *"--raw"*) echo '{"projectNumber":"123"}'; exit 0 ;;
    *get-ancestors*) echo '[{"type":"project","id":"test"}]'; exit 0 ;;
    *managed-folders*) echo '[]'; exit 0 ;;
    *get-iam-policy*)
        if [ "$mode" = audience ]; then echo '{"bindings":[{"members":["user:outside@example.org"]}]}'; else echo '{"bindings":[]}'; fi
        exit 0 ;;
esac
case "$2" in
    buckets)
        access=enforced; uniform=true; prefix=proof
        case "$mode" in
            public) access=inherited ;;
            acl) uniform=false ;;
            retention) prefix=other ;;
        esac
        printf '{"uniform_bucket_level_access":%s,"public_access_prevention":"%s","lifecycle_config":{"rule":[{"action":{"type":"Delete"},"condition":{"matchesPrefix":["%s/"],"age":7}}]}}\n' "$uniform" "$access" "$prefix"
        ;;
    cp)
        test "$3" = "--if-generation-match=0"
        test "$4" = "-"
        test "$(cat)" = test
        test "$mode" != upload
        if [ "$mode" = retry ]; then mkdir "$root/uploaded"; fi
        ;;
    objects)
        if [ "$mode" = retry ]; then test -d "$root/uploaded"; fi
        test "$mode" != upload
        echo '{"generation":"42","size":"4"}'
        ;;
    cat)
        case "$3" in *#42) ;; *) exit 1 ;; esac
        case "$mode" in
            late-public|late-retention|late-acl) printf '%s' "${mode#late-}" > "$root/mode" ;;
        esac
        if [ "$mode" = corrupt ]; then printf nope; else printf test; fi
        ;;
    *) exit 1 ;;
esac
