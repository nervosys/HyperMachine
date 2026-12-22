# Kubernetes Deployment

Deploy IronHypervisor on Kubernetes using Helm.

## Prerequisites

- Kubernetes 1.25+
- Helm 3.0+
- Privileged container support (for hypervisor)

## Install with Helm

```bash
# Add Helm repository
helm repo add ironhypervisor https://charts.ironhypervisor.io
helm repo update

# Install
helm install ironhypervisor ironhypervisor/ironhypervisor \
  --namespace ironhypervisor \
  --create-namespace \
  --set apiKey="your-secret-key"
```

## Configuration

```yaml
# values.yaml
replicaCount: 3

image:
  repository: ghcr.io/nervosys/ironhypervisor
  tag: latest

resources:
  requests:
    cpu: "2"
    memory: "4Gi"
  limits:
    cpu: "8"
    memory: "16Gi"

service:
  type: LoadBalancer
  port: 8080

persistence:
  enabled: true
  storageClass: "fast-ssd"
  size: 100Gi

config:
  apiKey: ""  # Set via --set or secret
  logLevel: "info"
  
securityContext:
  privileged: true  # Required for KVM
```

## Production Setup

```bash
helm install ironhypervisor ironhypervisor/ironhypervisor \
  --namespace ironhypervisor \
  --create-namespace \
  --values production-values.yaml \
  --set apiKey="$(kubectl get secret ih-secrets -o jsonpath='{.data.api-key}' | base64 -d)"
```

## Scaling

```bash
# Scale replicas
kubectl scale deployment ironhypervisor --replicas=5

# Horizontal Pod Autoscaler
kubectl autoscale deployment ironhypervisor --min=3 --max=10 --cpu-percent=70
```
