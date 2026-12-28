#!/bin/sh
set -eu
root=$(dirname "$0")
mode=$(cat "$root/mode")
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
        test "$(cat)" = test
        test "$mode" != upload
        ;;
    objects)
        test "$mode" != upload
        echo '{"generation":"42","size":"4"}'
        ;;
    cat)
        case "$3" in *#42) ;; *) exit 1 ;; esac
        if [ "$mode" = corrupt ]; then printf nope; else printf test; fi
        ;;
    *) exit 1 ;;
esac
