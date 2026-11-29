FROM python:3.13-alpine3.22@sha256:e81548ac35b07a3bd4805f275107592ef458b1e893c0e04d45aedaa19416cca5
WORKDIR /app
COPY monitoring/dex/exporter.py monitoring/dex/drill.py /app/
RUN mkdir /state && chown 65534:65534 /state
USER 65534:65534
EXPOSE 9800 9801
CMD ["python", "-I", "/app/exporter.py"]
