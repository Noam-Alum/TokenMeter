FROM debian:trixie-slim
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
       krb5-kdc krb5-admin-server krb5-user curl openssl python3 python3-gssapi ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY lab/kerberos/ /lab/
ENV KRB5_CONFIG=/lab/krb5.conf
WORKDIR /lab
