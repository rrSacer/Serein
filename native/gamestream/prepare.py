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
  curl_easy_setopt(curl, CURLOPT_CONNECTTIMEOUT, 5L);
  curl_easy_setopt(curl, CURLOPT_TIMEOUT, 25L);
  curl_easy_setopt(curl, CURLOPT_NOSIGNAL, 1L);
  curl_easy_setopt(curl, CURLOPT_PROTOCOLS, CURLPROTO_HTTP | CURLPROTO_HTTPS);''')
replace('http.c', 'size_t realsize = size * nmemb;', '''if (size && nmemb > SIZE_MAX / size) return 0;
  size_t realsize = size * nmemb;''')
replace('http.c', 'mem->memory = realloc(mem->memory, mem->size + realsize + 1);', '''if (realsize > 256 * 1024 || mem->size > 256 * 1024 - realsize) return 0;
  char *grown = realloc(mem->memory, mem->size + realsize + 1);
  if (!grown) return 0;
  mem->memory = grown;''')
replace('http.c', '#include <stdbool.h>', '#include <stdbool.h>\n#include <stdint.h>')
