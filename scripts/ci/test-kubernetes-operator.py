"""Render the operator chart with Helm and inspect the resulting Kubernetes objects."""

import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

import yaml


CHART = Path(__file__).resolve().parents[2] / "environments/charts/lightspeed-kubernetes-operator"
CONTROL = "operators"
WORKLOAD = "environments"


def helm(command, values, chart=CHART):
    return subprocess.run(
        ["helm", *command, str(chart), "--namespace", CONTROL, "-f", "-"],
        input=json.dumps(values), text=True, capture_output=True,
    )


class OperatorChart(unittest.TestCase):
    def manifests(self, values):
        lint = helm(["lint", "--strict"], values)
        self.assertEqual(lint.returncode, 0, lint.stdout + lint.stderr)
        result = helm(["template", "smoke", "--include-crds"], values)
        self.assertEqual(result.returncode, 0, result.stderr)
        return list(yaml.safe_load_all(result.stdout))

    def render(self, values):
        manifests = self.manifests(values)
        self.assertEqual(len(manifests), 9)
        return {
            (obj["kind"], obj["metadata"].get("namespace")): obj
            for obj in manifests
        }

    def test_public_image_defaults_to_app_version(self):
        values = VALUES.copy()
        del values["image"]
        deploy = self.render(values)["Deployment", CONTROL]
        container, = deploy["spec"]["template"]["spec"]["containers"]
        version = yaml.safe_load((CHART / "Chart.yaml").read_text())["appVersion"]
        self.assertEqual(container["image"], f"ghcr.io/smartcomputer-ai/lightspeed/provider-kubernetes:{version}")

    def test_render(self):
        objects = self.render(VALUES)
        self.assertEqual(set(objects), {
            ("CustomResourceDefinition", None),
            ("ServiceAccount", CONTROL), ("Deployment", CONTROL), ("Service", CONTROL),
            ("ConfigMap", CONTROL), ("NetworkPolicy", CONTROL), ("NetworkPolicy", WORKLOAD),
            ("Role", WORKLOAD), ("RoleBinding", WORKLOAD),
        })
        crd = objects["CustomResourceDefinition", None]
        generated = CHART / "crds/lightspeedenvironments.yaml"
        self.assertEqual(crd, yaml.safe_load(generated.read_text()))
        self.assertEqual(crd["metadata"]["name"], "lightspeedenvironments.environments.lightspeed.ai")
        self.assertEqual(crd["spec"]["scope"], "Namespaced")
        version, = crd["spec"]["versions"]
        self.assertEqual(version["name"], "v1alpha1")
        self.assertTrue(version["served"] and version["storage"])
        self.assertIn("status", version["subresources"])
        spec = version["schema"]["openAPIV3Schema"]["properties"]["spec"]
        template = spec["properties"]["template"]
        self.assertEqual(template["properties"]["applicationPort"]["type"], "integer")
        self.assertNotIn("applicationPort", template["required"])

        rules = objects["Role", WORKLOAD]["rules"]
        permissions = {}
        for rule in rules:
            for group in rule["apiGroups"]:
                for resource in rule["resources"]:
                    permissions.setdefault((group, resource), set()).update(rule["verbs"])
        group = crd["spec"]["group"]
        plural = crd["spec"]["names"]["plural"]
        # Finalizer cleanup patches environments, standalone Pods and PVCs.
        self.assertEqual(permissions, {
            (group, plural): {"get", "list", "watch", "create", "patch", "delete"},
            (group, plural + "/status"): {"patch"},
            ("", "pods"): {"get", "list", "watch", "create", "patch", "delete"},
            ("", "persistentvolumeclaims"): {"get", "list", "watch", "create", "patch", "delete"},
            ("", "services"): {"get", "list", "watch", "create", "delete"},
            ("apps", "statefulsets"): {"get", "list", "watch", "create", "delete"},
            ("networking.k8s.io", "networkpolicies"): {"get", "list", "watch", "create", "patch", "delete"},
        })
        deployment = objects["Deployment", CONTROL]["spec"]
        self.assertEqual(deployment["replicas"], 1)
        self.assertEqual(deployment["strategy"], {"type": "Recreate"})
        pod = deployment["template"]["spec"]
        container, = pod["containers"]
        self.assertEqual(container["image"], VALUES["image"])
        self.assertEqual(pod["imagePullSecrets"], VALUES["imagePullSecrets"])
        self.assertTrue(pod["securityContext"]["runAsNonRoot"])
        self.assertEqual(pod["securityContext"]["seccompProfile"]["type"], "RuntimeDefault")
        security = container["securityContext"]
        self.assertFalse(security["allowPrivilegeEscalation"])
        self.assertTrue(security["readOnlyRootFilesystem"])
        self.assertEqual(security["capabilities"]["drop"], ["ALL"])
        service = objects["Service", CONTROL]["spec"]
        self.assertEqual(service["selector"], deployment["selector"]["matchLabels"])
        self.assertEqual(service["ports"][0]["targetPort"], "http")
        for probe, path in [("livenessProbe", "/healthz"), ("readinessProbe", "/readyz")]:
            self.assertEqual(container[probe]["httpGet"], {"path": path, "port": "http"})
        binding = objects["RoleBinding", WORKLOAD]
        self.assertEqual(binding["roleRef"]["kind"], "Role")
        self.assertEqual(binding["roleRef"]["name"], objects["Role", WORKLOAD]["metadata"]["name"])
        self.assertEqual(binding["subjects"], [{
            "kind": "ServiceAccount", "name": pod["serviceAccountName"], "namespace": CONTROL,
        }])
        volumes = {v["name"]: v for v in pod["volumes"]}
        secret = volumes["credential"]["secret"]
        self.assertEqual(secret["secretName"], "existing-secret")
        self.assertEqual(secret["items"], [{"key": "token", "path": "credential"}])
        self.assertEqual(container["args"], ["serve", "--config", "/etc/lightspeed/config/config.json"])
        config = json.loads(objects["ConfigMap", CONTROL]["data"]["config.json"])
        self.assertEqual(config, {
            "workloadImagePullSecrets": [],
            "workloadEgress": [],
            "networkPolicies": {"enforced": False},
            "namespace": WORKLOAD, "listen": "0.0.0.0:8080",
            "credentialFile": "/etc/lightspeed/secret/credential", "templates": [TEMPLATE],
        })
        operator = service["selector"]
        workload = {"app.kubernetes.io/managed-by": "lightspeed-provider-kubernetes"}
        client = {"environments.lightspeed.ai/operator-client": "smoke"}
        for namespace, target, source, labels, port in [
            (WORKLOAD, workload, CONTROL, operator, 19091),
            (CONTROL, operator, "clients", client, 8080),
        ]:
            policy = objects["NetworkPolicy", namespace]["spec"]
            self.assertEqual(policy["podSelector"], {"matchLabels": target})
            if namespace == WORKLOAD:
                self.assertEqual(policy["policyTypes"], ["Ingress", "Egress"])
                self.assertEqual(policy["egress"], [])
            else:
                self.assertEqual(policy["policyTypes"], ["Ingress"])
                self.assertNotIn("egress", policy)
            self.assertEqual(policy["ingress"], [{
                "from": [{
                    "namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": source}},
                    "podSelector": {"matchLabels": labels},
                }],
                "ports": [{"protocol": "TCP", "port": port}],
            }])

    def test_application_ports_are_scoped_to_enabled_workloads(self):
        base = "https://apps.example.com:8443/"
        templates = [
            TEMPLATE,
            dict(TEMPLATE, templateId="web", applicationPort=1024),
            dict(TEMPLATE, templateId="another", applicationPort=1024),
            dict(TEMPLATE, templateId="persistent", applicationPort=65535, workspace={"size": "1Gi"}),
        ]
        manifests = self.manifests(VALUES | {"applicationBaseUrl": base, "templates": templates})
        config, = [obj for obj in manifests if obj["kind"] == "ConfigMap"]
        data = json.loads(config["data"]["config.json"])
        self.assertEqual(data["applicationBaseUrl"], base)
        self.assertEqual(data["templates"], templates)

        # A base URL alone grants no additional access.
        baseline = self.render(VALUES | {"applicationBaseUrl": "https://apps.example.com"})
        self.assertEqual(baseline["NetworkPolicy", WORKLOAD], self.render(VALUES)["NetworkPolicy", WORKLOAD])
        self.assertEqual(len(manifests), len(baseline) + 2)
        policies = [obj for obj in manifests if obj["kind"] == "NetworkPolicy"]
        self.assertEqual(len(policies), 4)
        for namespace in (CONTROL, WORKLOAD):
            policies.remove(baseline["NetworkPolicy", namespace])
        self.assertEqual(len({obj["metadata"]["name"] for obj in policies}), 2)
        expected = {"1024", "65535"}
        for obj in policies:
            self.assertEqual(obj["metadata"]["namespace"], WORKLOAD)
            policy = obj["spec"]
            labels = policy["podSelector"]["matchLabels"]
            port = labels["environments.lightspeed.ai/application-port"]
            expected.remove(port)
            self.assertEqual(policy["podSelector"], {"matchLabels": {
                "app.kubernetes.io/managed-by": "lightspeed-provider-kubernetes",
                "environments.lightspeed.ai/application-port": port,
            }})
            self.assertEqual(policy["policyTypes"], ["Ingress"])
            self.assertEqual(policy["ingress"], [{
                "from": [{
                    "namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": CONTROL}},
                    "podSelector": {"matchLabels": baseline["Service", CONTROL]["spec"]["selector"]},
                }],
                "ports": [{"protocol": "TCP", "port": int(port)}],
            }])

    def test_invalid_publishing_settings(self):
        for base in [
            "http://apps.example", "https://127.0.0.1", "https://[::1]",
            "https://user@apps.example", "https://apps.example/path", "https://apps.example?q",
            "https://apps.example#fragment", "https://-bad.example", "https://apps.example:0",
            "https://apps.example:65536", "https://" + "a" * 64 + ".example",
            "https://" + ("a" * 58 + ".") * 3 + "b" * 54,
        ]:
            with self.subTest(base=base):
                result = helm(["template", "smoke"], VALUES | {"applicationBaseUrl": base})
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("applicationBaseUrl", result.stderr)
        for port in [1023, 65536, 19091, "8080", 8080.5]:
            with self.subTest(port=port):
                values = VALUES | {
                    "applicationBaseUrl": "https://apps.example",
                    "templates": [dict(TEMPLATE, applicationPort=port)],
                }
                result = helm(["template", "smoke"], values)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("applicationPort", result.stderr)
        no_base = VALUES | {"templates": [dict(TEMPLATE, applicationPort=8080)]}
        result = helm(["template", "smoke"], no_base)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("applicationPort requires applicationBaseUrl", result.stderr)

    def test_persistent_workspace_catalog(self):
        templates = [
            TEMPLATE,
            dict(TEMPLATE, templateId="persistent", workspace={"size": "1Gi"}),
            dict(TEMPLATE, templateId="fast", workspace={"size": "2Gi", "storageClassName": "fast"}),
        ]
        mixed = self.render(VALUES | {"templates": templates})
        config = json.loads(mixed["ConfigMap", CONTROL]["data"]["config.json"])
        self.assertEqual(config["templates"], templates)
        ephemeral = self.render(VALUES)
        self.assertEqual(ephemeral["Role", WORKLOAD], mixed["Role", WORKLOAD])

    def test_invalid_workspace(self):
        for workspace in [
            True, {}, {"size": "0Gi"}, {"size": "1GB"}, {"size": 1},
            {"size": "1Gi", "storageClassName": ""},
            {"size": "1Gi", "storageClassName": "invalid/name"},
            {"size": "1Gi", "storageClass": "fast"},
        ]:
            with self.subTest(workspace=workspace):
                values = VALUES | {"templates": [dict(TEMPLATE, workspace=workspace)]}
                result = helm(["template", "smoke"], values)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("workspace", result.stderr)

    def test_workload_overrides(self):
        secrets = [{"name": "workload-registry"}, {"name": "mirror"}]
        rules = [
            {
                "to": [{
                    "namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": "kube-system"}},
                    "podSelector": {"matchLabels": {"k8s-app": "kube-dns"}},
                }],
                "ports": [{"protocol": "UDP", "port": 53}, {"protocol": "TCP", "port": 53}],
            },
            {"to": [{"ipBlock": {"cidr": "192.0.2.1/32"}}], "ports": [{"port": 443}]},
        ]
        objects = self.render(VALUES | {
            "workloadEgress": rules, "workloadImagePullSecrets": secrets,
            "networkPolicies": {"enforced": True},
        })
        policy = objects["NetworkPolicy", WORKLOAD]["spec"]
        self.assertEqual(policy["policyTypes"], ["Ingress", "Egress"])
        # A shared allowance would apply to every restricted machine.
        self.assertEqual(policy["egress"], [])
        self.assertNotIn("egress", objects["NetworkPolicy", CONTROL]["spec"])
        config = json.loads(objects["ConfigMap", CONTROL]["data"]["config.json"])
        self.assertEqual(config["workloadEgress"], rules)
        self.assertEqual(config["networkPolicies"], {"enforced": True})
        self.assertEqual(config["workloadImagePullSecrets"], secrets)
        pod = objects["Deployment", CONTROL]["spec"]["template"]["spec"]
        self.assertEqual(pod["imagePullSecrets"], VALUES["imagePullSecrets"])

    def test_invalid_values(self):
        for override in [
            {"imagePullSecrets": ["invalid"]},
            {"workloadImagePullSecrets": ["invalid"]},
            {"workloadImagePullSecrets": [{"name": ""}]},
            {"workloadEgress": {}},
            {"workloadEgress": [{"from": []}]},
            {"workloadEgress": [{"ports": [53]}]},
            {"workloadEgress": [{"to": [{"podSelektor": {}}]}]},
            {"workloadEgress": [{"to": [{"podSelector": {"matchLabel": {}}}]}]},
            {"workloadEgress": [{"to": [{"ipBlock": {"cidr": "10.0.0.0"}}]}]},
            {"workloadEgress": [{"to": [{"ipBlock": {"cidr": "10.0.0.0/8", "exept": []}}]}]},
            {"networkPolicies": {"enforced": "false"}},
            {"networkPolicies": {"enforce": True}},
            {"credentialSecret": {"name": ""}},
            {"workloadNamespace": CONTROL},
            {"clientNamespace": WORKLOAD},
            {"templates": []},
            {"templates": [TEMPLATE, TEMPLATE]},
            {"templates": [TEMPLATE, dict(TEMPLATE, templateId="other", image="example:latest")]},
            {"templates": [dict(TEMPLATE, image="example@sha256:abc")]},
        ]:
            with self.subTest(override=override):
                result = helm(["template", "smoke"], VALUES | override)
                self.assertNotEqual(result.returncode, 0)


class ChartRelease(unittest.TestCase):
    def setUp(self):
        # Exercise the scripts without writing to the checkout's dist/ or contacting a registry.
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.chart = self.root / "environments/charts" / CHART.name
        shutil.copytree(CHART, self.chart)
        release = self.root / "scripts/release"
        release.mkdir(parents=True)
        for action in ("package", "publish"):
            name = f"{action}-kubernetes-chart.sh"
            shutil.copy(CHART.parents[2] / "scripts/release" / name, release)
        self.package = release / "package-kubernetes-chart.sh"
        self.publish = release / "publish-kubernetes-chart.sh"
        self.version = "1.2.3"
        self.archive = self.root / "dist/charts" / f"{CHART.name}-{self.version}.tgz"
        self.registry = "ghcr.io/example/snapshot-builds"
        self.image = self.registry + "/provider-kubernetes@sha256:" + "b" * 64
        self.env = os.environ | {
            "GHCR_ROOT": self.registry, "CHART_TAG": "staging-123-1",
            "PATH": f"{self.root}:{os.environ['PATH']}",
            "LIGHTSPEED_PROVIDER_KUBERNETES_IMAGE": self.image,
        }
        oras = self.root / "oras"
        oras.write_text("""#!/usr/bin/env bash
set -euo pipefail
ref=$GHCR_ROOT/charts/lightspeed-kubernetes-operator:staging-123-1
case "$1" in
  push)
    test "$#" = 7
    test "$2" = --config
    test "$3" = config.json:application/vnd.cncf.helm.config.v1+json
    test "$4" = --export-manifest
    test "$6" = "$ref"
    file=lightspeed-kubernetes-operator-1.2.3.tgz
    test "$7" = "$file:application/vnd.cncf.helm.chart.content.v1.tar+gzip"
    cmp "$file" "$(dirname "$0")/dist/charts/$file"
    cp config.json "$(dirname "$0")/pushed-config.json"
    printf '{}' > "$5"
    ;;
  resolve)
    test "$2" = "$ref"
    echo "$RESOLVED_DIGEST"
    ;;
  *) exit 1 ;;
esac
""")
        oras.chmod(0o755)
        self.digest = "sha256:" + hashlib.sha256(b"{}").hexdigest()
        self.env["RESOLVED_DIGEST"] = self.digest

    def test_packaged_image_and_overrides(self):
        before = (self.chart / "values.yaml").read_bytes()
        subprocess.run([self.package, self.version, self.image], check=True)
        self.assertEqual((self.chart / "values.yaml").read_bytes(), before)
        for override in [None, VALUES["image"]]:
            values = VALUES.copy()
            if override is None:
                del values["image"]
            result = helm(["template", "smoke", "--include-crds"], values, self.archive)
            self.assertEqual(result.returncode, 0, result.stderr)
            manifests = list(yaml.safe_load_all(result.stdout))
            self.assertIn(yaml.safe_load((CHART / "crds/lightspeedenvironments.yaml").read_text()), manifests)
            deploy, = [obj for obj in manifests if obj["kind"] == "Deployment"]
            pod = deploy["spec"]["template"]["spec"]
            self.assertEqual(pod["containers"][0]["image"], override or self.image)
            self.assertEqual(pod["imagePullSecrets"], VALUES["imagePullSecrets"])

    def test_stage_only_and_verify_digest(self):
        subprocess.run([self.package, self.version, self.image], check=True)
        result = subprocess.run([self.publish, self.version], env=self.env, check=True, stdout=subprocess.PIPE, text=True)
        metadata = json.loads((self.root / "pushed-config.json").read_text())
        self.assertEqual(metadata["name"], CHART.name)
        self.assertEqual(metadata["version"], self.version)
        self.assertEqual(metadata["appVersion"], self.version)
        self.assertEqual(result.stdout, f"{self.registry}/charts/{CHART.name}@{self.digest}\n")

    def test_unsafe_publication_fails_without_naming_a_chart(self):
        subprocess.run([self.package, self.version, self.image], check=True)
        for override in [
            {"CHART_TAG": "with/slash"},
            {"LIGHTSPEED_PROVIDER_KUBERNETES_IMAGE": self.image.replace("b" * 64, "c" * 64)},
            {"RESOLVED_DIGEST": "sha256:" + "0" * 64},
        ]:
            with self.subTest(override=override):
                result = subprocess.run([self.publish, self.version], env=self.env | override, capture_output=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, b"")
        subprocess.run([self.package, self.version, "operator:local"], check=True)
        self.env.pop("LIGHTSPEED_PROVIDER_KUBERNETES_IMAGE")
        result = subprocess.run([self.publish, self.version], env=self.env, capture_output=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, b"")


TEMPLATE = {
    "templateId": "linux", "displayName": "Linux",
    "image": "registry.example:5000/team/envd@sha256:" + "a" * 64,
    "cpu": "500m", "memory": "512Mi", "ephemeralStorage": "2Gi",
}
VALUES = {
    "image": "registry.example:5000/team/operator:smoke",
    "imagePullSecrets": [{"name": "operator-registry"}],
    "credentialSecret": {"name": "existing-secret", "key": "token"},
    "workloadNamespace": WORKLOAD,
    "clientNamespace": "clients",
    "templates": [TEMPLATE],
}


if __name__ == "__main__":
    unittest.main()
