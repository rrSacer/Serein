"""Copy the pinned upstream pairing library, preserving notices, with bounded IPC/TLS fixes."""
from pathlib import Path
import shutil
import sys

source = Path(sys.argv[1]) / 'libgamestream'
target = Path(sys.argv[2])
target.mkdir(parents=True, exist_ok=True)
for name in ('client.c', 'client.h', 'http.c', 'http.h', 'mkcert.c', 'mkcert.h', 'xml.c', 'xml.h', 'errors.h'):
    shutil.copyfile(source / name, target / name)

def replace(name, old, new):
    path = target / name
    text = path.read_text()
    if text.count(old) != 1:
        raise RuntimeError(f'Pinned upstream changed: {name}: {old[:80]}')
    path.write_text(text.replace(old, new))

# Unique identity for each ephemeral viewer, rather than the upstream hardcoded ID.
replace('client.c', 'snprintf(unique_id,UNIQUEID_CHARS+1,"0123456789ABCDEF");',
        'unsigned char random_id[UNIQUEID_BYTES];\n    if (RAND_bytes(random_id, sizeof(random_id)) != 1) return GS_FAILED;\n    for (int i = 0; i < UNIQUEID_BYTES; i++) snprintf(unique_id + i * 2, 3, "%02x", random_id[i]);')
replace('client.c', 'while ((c = fgetc(fd)) != EOF) {',
        'while ((c = fgetc(fd)) != EOF) {\n    if (length + 2 >= sizeof(cert_hex)) { fclose(fd); return GS_INVALID; }')
# Do not let upstream printf output corrupt the binary IPC stream (main redirects stdout).
# Pin HTTPS to the certificate sent over the authenticated Serein control connection.
replace('http.c', 'curl_easy_setopt(curl, CURLOPT_SSL_VERIFYPEER, 0L);', '''const char *server_cert = getenv("SEREIN_MOONLIGHT_CERT");
  if (!server_cert) return GS_FAILED;
  curl_easy_setopt(curl, CURLOPT_SSL_VERIFYPEER, 1L);
  curl_easy_setopt(curl, CURLOPT_CAINFO, server_cert);
  /* Explicit SPKI pin also excludes any libcurl default CA directory. */
  FILE *trusted_file = fopen(server_cert, "r");
  X509 *trusted_cert = trusted_file ? PEM_read_X509(trusted_file, NULL, NULL, NULL) : NULL;
  if (trusted_file) fclose(trusted_file);
  EVP_PKEY *trusted_key = trusted_cert ? X509_get_pubkey(trusted_cert) : NULL;
  unsigned char *spki = NULL;
  int spki_length = trusted_key ? i2d_PUBKEY(trusted_key, &spki) : 0;
  if (spki_length <= 0) { EVP_PKEY_free(trusted_key); X509_free(trusted_cert); return GS_FAILED; }
  unsigned char hash[SHA256_DIGEST_LENGTH]; SHA256(spki, spki_length, hash);
  static char pin[64] = "sha256//";
  EVP_EncodeBlock((unsigned char *)pin + 8, hash, sizeof(hash));
  OPENSSL_free(spki); EVP_PKEY_free(trusted_key); X509_free(trusted_cert);
  curl_easy_setopt(curl, CURLOPT_PINNEDPUBLICKEY, pin);
  curl_easy_setopt(curl, CURLOPT_CONNECTTIMEOUT, 5L);
  curl_easy_setopt(curl, CURLOPT_TIMEOUT, 25L);
  curl_easy_setopt(curl, CURLOPT_NOSIGNAL, 1L);
  /* Media and invitation control use the peer route directly; NvHTTP must too. */
  curl_easy_setopt(curl, CURLOPT_NOPROXY, "*");
  /* A fresh connection makes Sunshine validate this viewer's client certificate
     for each authenticated request, including after pairing or another launch. */
  curl_easy_setopt(curl, CURLOPT_FORBID_REUSE, 1L);
  curl_easy_setopt(curl, CURLOPT_PROTOCOLS, CURLPROTO_HTTP | CURLPROTO_HTTPS);''')
replace('http.c', 'size_t realsize = size * nmemb;', '''if (size && nmemb > SIZE_MAX / size) return 0;
  size_t realsize = size * nmemb;''')
replace('http.c', 'mem->memory = realloc(mem->memory, mem->size + realsize + 1);', '''if (realsize > 256 * 1024 || mem->size > 256 * 1024 - realsize) return 0;
  char *grown = realloc(mem->memory, mem->size + realsize + 1);
  if (!grown) return 0;
  mem->memory = grown;''')
replace('http.c', '#include <stdbool.h>', '#include <stdbool.h>\n#include <stdint.h>\n#include <openssl/pem.h>\n#include <openssl/sha.h>')
# Sunshine's SHA-256 challenge is exactly 32 hash bytes + 16 challenge bytes.
# Reject odd, short, oversized and non-hex input before decoding any HTTP field.
replace('client.c', '#include "limits.h"', '#include "limits.h"\n#include "bounds.h"')
replace('client.c', 'char challenge_response_data_enc[64];', 'char challenge_response_data_enc[48];')
replace('client.c', 'if (strlen(result) / 2 > sizeof(challenge_response_data_enc)) {',
        'if (!serein_hex_length(result, sizeof(challenge_response_data_enc) * 2, sizeof(challenge_response_data_enc) * 2)) {')
replace('client.c', 'size_t plaincertlen = strlen(result)/2;', '''if (!serein_hex_length(result, 2, 16384)) { ret = GS_INVALID; goto cleanup; }
  size_t plaincertlen = strlen(result)/2;''')
replace('client.c', 'plaincert[plaincertlen] = 0;', '''plaincert[plaincertlen] = 0;
  /* HTTP pairing must name the exact identity delivered by the pinned broker. */
  BIO *received_bio = BIO_new_mem_buf(plaincert, plaincertlen);
  X509 *received_cert = received_bio ? PEM_read_bio_X509(received_bio, NULL, NULL, NULL) : NULL;
  const char *trusted_path = getenv("SEREIN_MOONLIGHT_CERT");
  FILE *trusted_file = trusted_path ? fopen(trusted_path, "r") : NULL;
  X509 *trusted_cert = trusted_file ? PEM_read_X509(trusted_file, NULL, NULL, NULL) : NULL;
  bool matching_cert = received_cert && trusted_cert && X509_cmp(received_cert, trusted_cert) == 0;
  if (trusted_file) fclose(trusted_file);
  BIO_free(received_bio); X509_free(received_cert); X509_free(trusted_cert);
  if (!matching_cert) { ret = GS_INVALID; goto cleanup; }''')
replace('client.c', 'size_t pairing_secret_len = strlen(result) / 2;', '''/* The isolated Sunshine host uses an RSA-2048 identity: 16 secret + 256 signature bytes. */
  if (!serein_hex_length(result, 544, 544)) { ret = GS_INVALID; goto cleanup; }
  size_t pairing_secret_len = strlen(result) / 2;''')
# Distinguish concurrent viewers behind the same address during PIN approval.
client_path = target / 'client.c'
text = client_path.read_text()
lines = []
for line in text.splitlines(keepends=True):
    if 'devicename=roth' in line:
        line = line.replace('devicename=roth', 'devicename=Serein-%s').replace('unique_id, uuid_str', 'unique_id, uuid_str, unique_id')
    lines.append(line)
client_path.write_text(''.join(lines))

replace('client.c', '  uuid_generate_random(uuid);\n  uuid_unparse(uuid, uuid_str);\n  int surround_info',
        '  if ((ret = load_serverinfo(server, true)) != GS_OK) goto cleanup;\n'
        '  uuid_generate_random(uuid);\n  uuid_unparse(uuid, uuid_str);\n  int surround_info')

# Every Serein helper has a fresh private directory. Discover only the advertised
# ports over HTTP; the first TLS request should use an already authorized identity.
client_path = target / 'client.c'
text = client_path.read_text()
begin = text.index('static int load_server_status(PSERVER_DATA server) {')
end = text.index('static void bytes_to_hex(', begin)
client_path.write_text(text[:begin] + """static int load_server_status(PSERVER_DATA server) {
  return load_serverinfo(server, false);
}

""" + text[end:])

# A different key alone leaves both upstream certificates with the same name and
# serial. Give OpenSSL independent issuer/subject names for independently paired viewers.
replace('mkcert.c', '    X509_NAME* name = X509_NAME_new();',
        '''    unsigned char identity[16];
    if (RAND_bytes(identity, sizeof(identity)) != 1) goto err;
    char common_name[48] = "Serein ";
    for (size_t i = 0; i < sizeof(identity); i++)
        snprintf(common_name + 7 + i * 2, 3, "%02x", identity[i]);
    X509_NAME* name = X509_NAME_new();''')
replace('mkcert.c', '(unsigned char*)"NVIDIA GameStream Client"', '(unsigned char*)common_name')
replace('mkcert.c', '#include "mkcert.h"', '#include "mkcert.h"\n#include <openssl/rand.h>')
