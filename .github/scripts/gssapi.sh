#!/usr/bin/env bash
# Runs inside the disposable interop container, with /sasl mounted read-only.
set -euo pipefail
[[ -x /sasl && $HOSTNAME == svn.test ]]
cd "$(mktemp -d)"
export HOME="$PWD" SASL_CONF_PATH="$PWD"
export KRB5_CONFIG="$PWD/krb5.conf" KRB5_KDC_PROFILE="$PWD/kdc.conf"
export KRB5_KTNAME="$PWD/server.keytab"

cat > krb5.conf <<EOF
[libdefaults]
 default_realm = SVN.TEST
 dns_canonicalize_hostname = false
 rdns = false
[realms]
 SVN.TEST = {
  kdc = 127.0.0.1:8888
 }
EOF
cat > kdc.conf <<EOF
[kdcdefaults]
 kdc_listen = 127.0.0.1:8888
 kdc_tcp_listen = 127.0.0.1:8888
[realms]
 SVN.TEST = {
  database_name = $PWD/principal
  key_stash_file = $PWD/stash
 }
EOF

kdb5_util create -s -P "$(cat /proc/sys/kernel/random/uuid)"
kadmin.local -q 'addprinc -randkey alice'
kadmin.local -q 'ktadd -k user.keytab alice'
kadmin.local -q 'addprinc -randkey svn/svn.test'
kadmin.local -q 'ktadd -k server.keytab svn/svn.test'
krb5kdc -P "$PWD/kdc.pid"
kinit -k -t user.keytab alice

echo 'mech_list: GSSAPI' > svn.conf
mkdir repos
svnserve -d --listen-host 127.0.0.1 --root "$PWD/repos"
for mode in auth default integrity encrypted; do
    echo "GSSAPI $mode"
    repo="$PWD/repos/$mode"
    svnadmin create "$repo"
    svn mkdir -q -m init "file://$repo/trunk"
    cat > "$repo/conf/svnserve.conf" <<EOF
[general]
anon-access = none
realm = SVN.TEST
[sasl]
use-sasl = true
EOF
    case "$mode" in
        auth) echo 'max-encryption = 0' ;;
        default) ;;
        integrity) printf 'min-encryption = 1\nmax-encryption = 1\n' ;;
        encrypted) echo 'min-encryption = 56' ;;
    esac >> "$repo/conf/svnserve.conf"

    result=$(SVN_URL="svn://svn.test/$mode" timeout 15 /sasl)
    echo "$result"
    [[ $result == 'HEAD r1' ]]
done
