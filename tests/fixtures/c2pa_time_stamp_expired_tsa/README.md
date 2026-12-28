# A time stamp whose TSA certificates have expired

One detached RFC 3161 reply, and the root certificate of the throwaway TSA
that signed it. Both of that TSA's certificates, root and leaf, were issued
for two minutes and have expired. The keys were discarded; they signed this
fixture only and hold no trust.

| file | what |
|---|---|
| `detached.tsr` | a granted `TimeStampResp` over SHA-256 of [`spec/fixtures/c2pa_witness_profile_v1/manifest.c2pa`](../../../spec/fixtures/c2pa_witness_profile_v1/manifest.c2pa) (`10b8647b99b2ad8d18b3994a3c21e9c2809df33eca10517290205f53fd5c76ec`), genTime `20261228184251Z` |
| `tsa_anchor.crt` | the TSA's root (PEM), valid 2026-12-28T18:42:51Z to 2026-12-28T18:44:51Z, as was the leaf the token embeds |

## What it is for

[`tests/c2pa_time_stamp.rs`](../../c2pa_time_stamp.rs)
(`a_token_outlives_its_tsa_certificates`) holds profile rule 24 to reading a
TSA's certificates at the token's `genTime`, not at the time of checking: a
time stamp has to stay checkable after the certificate that signed it
expires. The test first asserts that the root here has expired, so it cannot
pass for the wrong reason.

The profile's own time-stamped fixture
(`spec/fixtures/c2pa_witness_profile_v1_time_stamp/`) was made with
certificates issued for two days. Its check keeps passing after they expire
for the reason this fixture tests.

## Seen once, by hand, when it was made

Not a claim any job repeats. With OpenSSL 3.0.13, from this directory:

```sh
M=../../../spec/fixtures/c2pa_witness_profile_v1/manifest.c2pa
openssl ts -verify -data $M -in detached.tsr -CAfile tsa_anchor.crt
# before 18:44:51Z:  Verification: OK
# after:             certificate has expired / Verification: FAILED
openssl ts -verify -data $M -in detached.tsr -CAfile tsa_anchor.crt -attime 1798483371
# after:             Verification: OK
```

A tool that evaluates certificates at the current time has to be told the
token's time. `c2pa_profile check --tsa-anchor tsa_anchor.crt --time-stamp
detached.tsr` printed `checked against the pinned TSA certificate` both
before and after the two minutes were up.

## To regenerate

Needed only when the base fixture's `manifest.c2pa` changes: the token
covers its exact bytes. From an empty scratch directory, with `REPO` the
checkout and a `c2pa_profile` built with `--features c2pa-export`:

```sh
mkdir -p ca/newcerts && : > ca/index.txt && echo 1000 > ca/serial && echo 01 > tsa_serial
cat > ca.cnf <<'EOF'
[ req ]
distinguished_name = dn
prompt = no
[ dn ]
CN = SecuraCV Short-Lived Test Root
O = Fixture Only
[ ca ]
default_ca = fixture_ca
[ fixture_ca ]
dir = ./ca
database = $dir/index.txt
new_certs_dir = $dir/newcerts
serial = $dir/serial
default_md = sha256
policy = any
unique_subject = no
[ any ]
commonName = supplied
organizationName = optional
[ ca_cert ]
basicConstraints = critical,CA:true
keyUsage = critical,keyCertSign,cRLSign
[ tsa_cert ]
extendedKeyUsage = critical,timeStamping
keyUsage = critical,digitalSignature
basicConstraints = CA:false
EOF
cat > tsa.cnf <<'EOF'
[ req ]
distinguished_name = dn
prompt = no
[ dn ]
CN = SecuraCV Short-Lived Test TSA
O = Fixture Only
[ tsa ]
default_tsa = tsa_config1
[ tsa_config1 ]
serial = ./tsa_serial
crypto_device = builtin
signer_cert = ./tsa.crt
signer_key = ./tsa.key
default_policy = 1.3.6.1.4.1.13762.3
digests = sha256
accuracy = secs:1
ordering = no
tsa_name = no
ess_cert_id_chain = no
signer_digest = sha256
EOF
START=$(date -u +%y%m%d%H%M%SZ); END=$(date -u -d '+120 seconds' +%y%m%d%H%M%SZ)
openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -keyout root.key -out root.csr -nodes -config ca.cnf
openssl ca -batch -selfsign -config ca.cnf -keyfile root.key -in root.csr -out root.crt -notext \
  -startdate $START -enddate $END -extensions ca_cert
openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -keyout tsa.key -out tsa.csr -nodes -config tsa.cnf
openssl ca -batch -config ca.cnf -keyfile root.key -cert root.crt -in tsa.csr -out tsa.crt -notext \
  -startdate $START -enddate $END -extensions tsa_cert
c2pa_profile time-stamp-query --manifest $REPO/spec/fixtures/c2pa_witness_profile_v1/manifest.c2pa --out q.tsq
OPENSSL_CONF=tsa.cnf openssl ts -reply -queryfile q.tsq -out detached.tsr -section tsa_config1
cp root.crt tsa_anchor.crt && rm root.key tsa.key
```

Copy `detached.tsr` and `tsa_anchor.crt` here, update the table above, and
commit after the two minutes are up: the test refuses a root that is still
valid.
