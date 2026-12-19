# A WireGuard endpoint that admits one temporary peer per CI job and lets it
# reach only the pin service's HTTPS port. See ../README.md.
FROM alpine:3.25
RUN apk add --no-cache iproute2 iptables openssl py3-jwt py3-cryptography python3 socat wireguard-tools-wg
COPY gateway.sh enroll.py /app/
EXPOSE 51821/udp 51821/tcp
ENTRYPOINT ["/app/gateway.sh"]
