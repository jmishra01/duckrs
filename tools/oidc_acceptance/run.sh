#!/bin/zsh
# The token-login check of pintail-server against a real OIDC provider (docs/PINTAIL_SERVER_DESIGN.md §11, phase 3):
# Keycloak, in Docker, over HTTPS. It makes a realm with a client `pintail` (password grant, `aud` pintail, a
# hardcoded claim `pintail_databases` = "sales") and users carol (in [[users]], may open sales and hr) and dave (not
# in [[users]]: the claim lets him open sales only), then checks over Postgres (psql) and Flight SQL
# (tests/real_provider.rs) that:
#   - tokens log in, keys fetched from jwks_uri, carol to both databases, dave to sales only;
#   - a token of another user, and a token with a changed signature, are refused;
#   - a token of a key the provider made after the server fetched its keys logs in (the server fetches them again);
#   - a Postgres session ends at its first statement after its token expires;
#   - the audit log has the logins.
#
#   tools/oidc_acceptance/run.sh [keycloak image, default quay.io/keycloak/keycloak:25.0.5]
#
# The image must be there already: the script pulls nothing (docker run --pull never). Needs docker, psql, curl and
# jq, and builds pintail-server and the test in $CARGO_TARGET_DIR or target/ (debug). It works in a temporary
# directory with the test certificates of crates/pintail-server/tests/tls, and removes the container at the end.
set -eu
here=${0:a:h}
root=${here:h:h}
image=${1:-quay.io/keycloak/keycloak:25.0.5}
target=${CARGO_TARGET_DIR:-$root/target}
tls=$root/crates/pintail-server/tests/tls
kc_port=18443
pg_port=15433
flight_port=15434
issuer=https://localhost:$kc_port/realms/pintail
work=$(mktemp -d)
container=pintail-oidc-$$
mkdir -p $work/data

(cd $root && cargo build --offline -q -p pintail-server && cargo test --offline -q -p pintail-server --test real_provider --no-run 2>/dev/null)

docker run -d --pull never --name $container -p 127.0.0.1:$kc_port:8443 -v $tls:/tls:ro \
	-e KEYCLOAK_ADMIN=admin -e KEYCLOAK_ADMIN_PASSWORD=admin $image start-dev \
	--https-certificate-file=/tls/server.crt --https-certificate-key-file=/tls/server.key > /dev/null
server=
cleanup() {
	[[ -n $server ]] && { kill $server 2>/dev/null; wait $server 2>/dev/null || true; }
	docker rm -f $container > /dev/null 2>&1 || true
	rm -rf $work
}
trap cleanup EXIT
for _ in {1..120}; do
	curl -sf --cacert $tls/ca.crt https://localhost:$kc_port/realms/master > /dev/null && break
	sleep 1
done
curl -sf --cacert $tls/ca.crt https://localhost:$kc_port/realms/master > /dev/null || { docker logs $container | tail -20; exit 1; }

kc() { docker exec $container /opt/keycloak/bin/kcadm.sh "$@"; }
kc config credentials --server http://localhost:8080 --realm master --user admin --password admin 2>/dev/null
kc create realms -s realm=pintail -s enabled=true -s accessTokenLifespan=120 2>/dev/null
kc create clients -r pintail -s clientId=pintail -s publicClient=true -s directAccessGrantsEnabled=true \
	-s standardFlowEnabled=false 2>/dev/null
client_id=$(kc get clients -r pintail -q clientId=pintail --fields id --format csv --noquotes)
kc create clients/$client_id/protocol-mappers/models -r pintail -s name=audience -s protocol=openid-connect \
	-s protocolMapper=oidc-audience-mapper -s 'config."included.custom.audience"=pintail' \
	-s 'config."access.token.claim"=true' 2>/dev/null
kc create clients/$client_id/protocol-mappers/models -r pintail -s name=databases -s protocol=openid-connect \
	-s protocolMapper=oidc-hardcoded-claim-mapper -s 'config."claim.name"=pintail_databases' \
	-s 'config."claim.value"=sales' -s 'config."jsonType.label"=String' -s 'config."access.token.claim"=true' 2>/dev/null
for user in carol dave; do
	kc create users -r pintail -s username=$user -s enabled=true -s email=$user@example.com -s emailVerified=true \
		-s firstName=$user -s lastName=Test 2>/dev/null
	kc set-password -r pintail --username $user --new-password pw-$user 2>/dev/null
done

token() {
	curl -sf --cacert $tls/ca.crt https://localhost:$kc_port/realms/pintail/protocol/openid-connect/token \
		-d grant_type=password -d client_id=pintail -d username=$1 -d password=pw-$1 | jq -r .access_token
}
# the key id of a token: its header's kid
kid() { echo ${1%%.*} | tr '_-' '/+' | jq -Rr '@base64d | fromjson | .kid'; }

cat > $work/server.toml <<TOML
listen = "127.0.0.1:$pg_port"
data_dir = "$work/data"
[tls]
cert = "$tls/server.crt"
key = "$tls/server.key"
[flight]
listen = "127.0.0.1:$flight_port"
[audit]
path = "$work/audit.jsonl"
statements = "none"
[oidc]
issuer = "$issuer"
audience = "pintail"
jwks_uri = "$issuer/protocol/openid-connect/certs"
jwks_ca_path = "$tls/ca.crt"
user_claim = "preferred_username"
leeway_secs = 0
databases_claim = "pintail_databases"
[[users]]
name = "carol"
databases = ["sales", "hr"]
TOML
$target/debug/pintail-server serve -c $work/server.toml 2> $work/server.log &
server=$!
for _ in {1..100}; do nc -z 127.0.0.1 $pg_port 2>/dev/null && break; sleep 0.1; done
# the first fetch of the keys
for _ in {1..50}; do grep -q "fetched" $work/server.log && break; sleep 0.1; done

failures=0
check() { # name, then a command that must succeed
	local name=$1
	shift
	if "$@" > $work/out 2>&1; then
		print "ok   $name"
	else
		print "FAIL $name"
		sed 's/^/     /' $work/out
		failures=$((failures + 1))
	fi
}
psql_as() { # user, token, database, sql
	PGPASSWORD=$2 psql "host=localhost port=$pg_port user=$1 dbname=$3 sslmode=verify-full sslrootcert=$tls/ca.crt" \
		-X -At -c "$4"
}
refused() { # what the error must say, then the command
	local want=$1
	shift
	if "$@" > $work/refused 2>&1; then
		echo "not refused"
		return 1
	fi
	grep -q "$want" $work/refused || { cat $work/refused; return 1; }
}

carol=$(token carol)
dave=$(token dave)
check "postgres: carol's token opens sales" psql_as carol $carol sales "SELECT 1"
check "postgres: carol's token opens hr" psql_as carol $carol hr "SELECT 1"
check "postgres: dave (claim) opens sales" psql_as dave $dave sales "SELECT 1"
check "postgres: dave (claim) may not open hr" refused "permission denied" psql_as dave $dave hr "SELECT 1"
check "postgres: carol's token does not log in dave" refused "token authentication failed" psql_as dave $carol sales "SELECT 1"
forged=${carol%.*}.$( [[ ${carol##*.} == A* ]] && echo B || echo A )${${carol##*.}:1}
check "postgres: a changed signature is refused" refused "signature" psql_as carol $forged sales "SELECT 1"
check "flight: tokens of carol and dave, and a changed signature" \
	env PINTAIL_FLIGHT=localhost:$flight_port PINTAIL_CA=$tls/ca.crt LISTED_TOKEN=$carol CLAIMED_TOKEN=$dave \
	cargo test --offline -q --manifest-path $root/Cargo.toml -p pintail-server --test real_provider -- --ignored

# a new key, which the provider signs with from now on (a higher priority)
realm_id=$(kc get realms/pintail --fields id --format csv --noquotes)
kc create components -r pintail -s name=rotated -s providerId=rsa-generated -s providerType=org.keycloak.keys.KeyProvider \
	-s parentId=$realm_id -s 'config.priority=["500"]' -s 'config.keySize=["2048"]' 2>/dev/null
rotated=$(token carol)
check "the new token is signed with another key" test "$(kid $carol)" != "$(kid $rotated)"
check "postgres: a token of the new key logs in" psql_as carol $rotated sales "SELECT 1"

# a session ends with its token: tokens of 15 s from now on
kc update realms/pintail -s accessTokenLifespan=15 2>/dev/null
short=$(token carol)
expiring() {
	{ echo "SELECT 'before';"; sleep 18; echo "SELECT 'after';"; } |
		PGPASSWORD=$short psql "host=localhost port=$pg_port user=carol dbname=sales sslmode=verify-full sslrootcert=$tls/ca.crt" -X -At 2>&1 |
		tee $work/expiring
	grep -q '^before$' $work/expiring && grep -q 'expired' $work/expiring && ! grep -q '^after$' $work/expiring
}
check "postgres: a session ends when its token expires" expiring

check "the audit log has the logins" zsh -c "
	jq -e -s '[.[] | select(.event == \"login\" and .outcome == \"ok\" and .user == \"dave\")] | length >= 2' $work/audit.jsonl &&
	jq -e -s '[.[] | select(.event == \"login\" and .outcome == \"failed\")] | length >= 3' $work/audit.jsonl &&
	jq -e -s '[.[] | select(.event == \"session closed\" and .ended == \"token expired\")] | length == 1' $work/audit.jsonl"

if ((failures > 0)); then
	print "\n$failures checks failed; the server's log:"
	tail -30 $work/server.log
	exit 1
fi
print "\nall checks passed"
