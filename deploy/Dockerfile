# The PWA (static files from `nix build`) plus WebDAV, same origin, on Apache.
FROM httpd:2.4-alpine
COPY httpd.conf /usr/local/apache2/conf/httpd.conf
COPY site/ /usr/local/apache2/htdocs/
RUN apk add --no-cache apr-util-dbm_gdbm && mkdir -p /usr/local/apache2/var && chown daemon:daemon /usr/local/apache2/var
