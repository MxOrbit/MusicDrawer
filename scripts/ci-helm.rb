require "json"
require "open3"
require "tmpdir"
require "yaml"

def helm(*args)
  stdout, stderr, status = Open3.capture3("helm", *args)
  raise "helm #{args.join(' ')} failed:\n#{stderr}#{stdout}" unless status.success?
  stdout
end

def equal(expected, actual, label)
  return if expected == actual

  raise "#{label}: expected #{expected.inspect}, got #{actual.inspect}"
end

def check(label)
  yield
  puts "PASS #{label}"
rescue StandardError => error
  abort "FAIL #{label}: #{error.message}"
end

def resources(objects, kind)
  objects.select { |object| object.fetch("kind") == kind }
end

def resource(objects, kind)
  matches = resources(objects, kind)
  equal(1, matches.size, "#{kind} count")
  matches.first
end

def render(chart, *values)
  YAML.load_stream(helm("template", "ci", chart, "--namespace", "ci",
    "--api-versions", "gateway.networking.k8s.io/v1",
    "--api-versions", "gateway.networking.k8s.io/v1/HTTPRoute", *values)).compact
end

def reject(chart, diagnosis, *values)
  stdout, stderr, status = Open3.capture3("helm", "template", "ci", chart, *values)
  label = values.empty? ? "chart defaults" : values.join(" ")
  raise "#{label} rendered successfully" if status.success?
  raise "#{label}: expected #{diagnosis.inspect}, got:\n#{stderr}#{stdout}" unless diagnosis.match?(stderr)
end

def pod(objects)
  resource(objects, "Deployment").fetch("spec").fetch("template").fetch("spec")
end

def container(objects)
  pod(objects).fetch("containers").first
end

def mount(objects, path)
  container(objects).fetch("volumeMounts", []).find { |entry| entry["mountPath"] == path }
end

def claim(objects, path)
  volume_name = mount(objects, path).fetch("name")
  volume = pod(objects).fetch("volumes").find { |entry| entry["name"] == volume_name }
  volume.fetch("persistentVolumeClaim").fetch("claimName")
end

def generated_claim(objects, path, size, storage_class = nil)
  name = claim(objects, path)
  pvc = resources(objects, "PersistentVolumeClaim").find { |entry| entry.dig("metadata", "name") == name }
  raise "missing generated PVC #{name} for #{path}" unless pvc

  equal("keep", pvc.dig("metadata", "annotations", "helm.sh/resource-policy"), "#{path} PVC retention")
  equal(size, pvc.dig("spec", "resources", "requests", "storage"), "#{path} PVC size")
  equal(storage_class, pvc.dig("spec", "storageClassName"), "#{path} PVC storage class")
end

def database_url(objects)
  container(objects).fetch("env", []).find { |entry| entry["name"] == "DATABASE_URL" }
end

def service_backend(objects, name, port)
  service = resource(objects, "Service")
  equal(service.dig("metadata", "name"), name, "backend service")
  ports = service.fetch("spec").fetch("ports")
  return if port && ports.any? { |entry| [entry["port"], entry["name"]].include?(port) }

  raise "backend port #{port.inspect} is absent from the Service"
end

chart = File.expand_path("../charts/musicdrawer", __dir__)
abort "Missing Helm chart at #{chart}" unless File.file?(File.join(chart, "Chart.yaml"))

existing_music = ["--set-string", "music.existingClaim=library-existing"]
image_repository = "ghcr.io/mxorbit/musicdrawer"
ingress_hosts = ["music.example.test", "library.example.test"]
route_hosts = ["gateway.example.test"]
parent_refs = [{ "name" => "public-gateway", "namespace" => "network", "sectionName" => "https" }]

check("existing music claim and default SQLite storage") do
  helm("lint", chart, "--strict", *existing_music)
  objects = render(chart, *existing_music, "--set-string", "music.subPath=collections/audio")
  deployment = resource(objects, "Deployment").fetch("spec")
  equal(1, deployment["replicas"], "replicas")
  equal("Recreate", deployment.dig("strategy", "type"), "deployment strategy")
  security = pod(objects).fetch("securityContext")
  equal([true, 10001, 10001], security.values_at("runAsNonRoot", "runAsUser", "runAsGroup"), "default pod identity")
  equal(false, security.key?("fsGroup"), "default fsGroup presence")

  equal("library-existing", claim(objects, "/music"), "music claim")
  equal("collections/audio", mount(objects, "/music")["subPath"], "music subPath")
  equal(1, resources(objects, "PersistentVolumeClaim").size, "generated PVC count")
  generated_claim(objects, "/data", "1Gi")
  equal(0, resources(objects, "Ingress").size, "default Ingress count")
  equal(0, resources(objects, "HTTPRoute").size, "default HTTPRoute count")
  credentials = container(objects).fetch("env", []).map { |entry| entry.fetch("name") }
  equal([], credentials & %w[DISCOGS_TOKEN ACOUSTID_API_KEY ACOUSTID_USER_KEY], "unconfigured provider credentials")
  history = container(objects).fetch("env").find { |entry| entry["name"] == "JOB_HISTORY_RETENTION_DAYS" }
  equal("30", history.fetch("value"), "default job history retention")
  busy = container(objects).fetch("env").find { |entry| entry["name"] == "FILE_BUSY_TIMEOUT_MINUTES" }
  equal("30", busy.fetch("value"), "default file busy timeout")
  grace = container(objects).fetch("env").find { |entry| entry["name"] == "CLEANUP_GRACE_HOURS" }
  equal("24", grace.fetch("value"), "default automatic cleanup grace period")
  app_version = YAML.safe_load(helm("show", "chart", chart)).fetch("appVersion")
  equal("#{image_repository}:#{app_version}", container(objects)["image"], "source chart image")
end

check("pod identity and volume groups can be set explicitly") do
  settings = {
    "runAsUser" => 11001, "runAsGroup" => 11002, "supplementalGroups" => [12001, 12002],
    "fsGroup" => 13001, "fsGroupChangePolicy" => "OnRootMismatch"
  }
  objects = render(chart, *existing_music, "--set-json", "podSecurityContext=#{settings.to_json}")
  security = pod(objects).fetch("securityContext")
  settings.each { |key, value| equal(value, security[key], "pod security context #{key}") }
end

check("generated music and SQLite claims use independent storage classes") do
  objects = render(chart, "--set", "music.create=true", "--set-string",
    "music.size=64Gi,music.storageClassName=library-nas,database.sqlite.size=3Gi,database.sqlite.storageClassName=database-ssd")
  equal(2, resources(objects, "PersistentVolumeClaim").size, "generated PVC count")
  generated_claim(objects, "/music", "64Gi", "library-nas")
  generated_claim(objects, "/data", "3Gi", "database-ssd")

  objects = render(chart, *existing_music, "--set-string", "database.sqlite.storageClassName=")
  generated_claim(objects, "/data", "1Gi", "")
end

check("existing SQLite claim and Ingress with string hosts and TLS") do
  tls = [{ "hosts" => ingress_hosts, "secretName" => "music-tls" }]
  objects = render(chart, *existing_music, "--set", "ingress.enabled=true",
    "--set-string", "database.sqlite.existingClaim=database-existing,ingress.className=edge",
    "--set-json", "ingress.hosts=#{ingress_hosts.to_json}", "--set-json", "ingress.tls=#{tls.to_json}")
  equal("database-existing", claim(objects, "/data"), "SQLite claim")
  equal(0, resources(objects, "PersistentVolumeClaim").size, "generated PVC count")
  equal(0, resources(objects, "HTTPRoute").size, "HTTPRoute count")
  ingress = resource(objects, "Ingress")
  equal("networking.k8s.io/v1", ingress["apiVersion"], "Ingress API version")
  spec = ingress.fetch("spec")
  equal("edge", spec["ingressClassName"], "Ingress class")
  equal(tls, spec["tls"], "Ingress TLS")
  rules = spec.fetch("rules")
  equal(ingress_hosts, rules.map { |rule| rule["host"] }, "Ingress hosts")
  rules.each do |rule|
    path = rule.fetch("http").fetch("paths").find { |entry| entry["path"] == "/" }
    equal("Prefix", path.fetch("pathType"), "Ingress path type")
    backend = path.fetch("backend").fetch("service")
    service_backend(objects, backend["name"], backend.dig("port", "number") || backend.dig("port", "name"))
  end
end

check("PostgreSQL uses the requested Secret and HTTPRoute works independently") do
  postgres = ["--set-string", "database.type=postgresql,database.postgresql.existingSecret=postgres-auth"]
  objects = render(chart, *existing_music, *postgres, "--set", "httpRoute.enabled=true",
    "--set-json", "httpRoute.parentRefs=#{parent_refs.to_json}", "--set-json", "httpRoute.hostnames=#{route_hosts.to_json}")
  equal(0, resources(objects, "PersistentVolumeClaim").size, "generated PVC count")
  equal("library-existing", claim(objects, "/music"), "music claim")
  equal(nil, mount(objects, "/data"), "SQLite mount in PostgreSQL mode")
  url = database_url(objects)
  equal(nil, url["value"], "literal DATABASE_URL")
  equal("postgres-auth", url.dig("valueFrom", "secretKeyRef", "name"), "PostgreSQL Secret name")
  equal("DATABASE_URL", url.dig("valueFrom", "secretKeyRef", "key"), "default PostgreSQL Secret key")
  equal(0, resources(objects, "Secret").size, "generated Secret count")
  equal(0, resources(objects, "Ingress").size, "Ingress count")
  route = resource(objects, "HTTPRoute")
  equal("gateway.networking.k8s.io/v1", route["apiVersion"], "HTTPRoute API version")
  spec = route.fetch("spec")
  equal(parent_refs, spec["parentRefs"], "HTTPRoute parent references")
  equal(route_hosts, spec["hostnames"], "HTTPRoute hostnames")
  backends = spec.fetch("rules").flat_map { |rule| rule.fetch("backendRefs") }
  equal(1, backends.size, "HTTPRoute backend count")
  service_backend(objects, backends.first["name"], backends.first["port"])

  objects = render(chart, *existing_music, *postgres, "--set-string", "database.postgresql.secretKey=pg-url")
  equal("pg-url", database_url(objects).dig("valueFrom", "secretKeyRef", "key"), "custom PostgreSQL Secret key")
end

check("AcoustID uses both default keys from the configured Secret") do
  objects = render(chart, *existing_music, "--set-string", "providers.acoustid.existingSecret=acoustid-auth")
  env = container(objects).fetch("env").to_h { |entry| [entry.fetch("name"), entry] }
  equal({ "name" => "acoustid-auth", "key" => "ACOUSTID_API_KEY" },
    env.fetch("ACOUSTID_API_KEY").dig("valueFrom", "secretKeyRef"), "default AcoustID application key ref")
  equal({ "name" => "acoustid-auth", "key" => "ACOUSTID_USER_KEY", "optional" => true },
    env.fetch("ACOUSTID_USER_KEY").dig("valueFrom", "secretKeyRef"), "default AcoustID user key ref")
end

check("source cache TTL defaults to 30 and preserves zero for both databases") do
  postgres = ["--set-string", "database.type=postgresql,database.postgresql.existingSecret=postgres-auth"]
  [[], postgres].each do |database|
    label = database.empty? ? "SQLite" : "PostgreSQL"
    { nil => "30", 0 => "0", 7 => "7" }.each do |override, expected|
      values = override.nil? ? [] : ["--set", "server.sourceCacheTtlDays=#{override}"]
      objects = render(chart, *existing_music, *database, *values)
      ttl = container(objects).fetch("env").find { |entry| entry["name"] == "SOURCE_CACHE_TTL_DAYS" }
      equal(expected, ttl.fetch("value"), "#{label} source cache TTL")
    end
  end
end

check("first-class runtime settings reach the container, volumes and routes") do
  provider_env = {
    "musicbrainz" => "MUSICBRAINZ_BASE_URL", "coverArt" => "COVER_ART_BASE_URL",
    "lrclib" => "LRCLIB_BASE_URL", "discogs" => "DISCOGS_BASE_URL", "acoustid" => "ACOUSTID_BASE_URL",
    "qqmusic" => "QQMUSIC_BASE_URL", "netease" => "NETEASE_BASE_URL", "kugou" => "KUGOU_BASE_URL",
    "migu" => "MIGU_BASE_URL", "kuwo" => "KUWO_BASE_URL"
  }
  providers = provider_env.keys.to_h { |name| [name, { "baseUrl" => "https://#{name.downcase}.example.test" }] }
  credentials = {
    "discogs" => ["DISCOGS_TOKEN", "discogs-auth", "token"],
    "acoustid" => ["ACOUSTID_API_KEY", "acoustid-auth", "api-key"]
  }
  credentials.each do |provider, (_, name, key)|
    providers.fetch(provider).merge!("existingSecret" => name, "secretKey" => key)
  end
  providers.fetch("acoustid")["userSecretKey"] = "user-key"

  host = "127.0.0.2"
  port = 3817
  music_path = "/volumes/library"
  sqlite_path = "/state/sqlite/catalog.db"
  log_filter = "musicdrawer=debug,sqlx=warn"
  static_dir = "/opt/musicdrawer/web"
  proxy = "http://proxy.example.test:3128"
  settings = {
    "server" => { "bindHost" => host, "port" => port, "logFilter" => log_filter, "staticDir" => static_dir,
      "jobHistoryRetentionDays" => 14, "fileBusyTimeoutMinutes" => 0, "cleanupGraceHours" => 0 },
    "music.mountPath" => music_path, "database.sqlite.path" => sqlite_path, "providers" => providers,
    "httpRoute" => { "enabled" => true, "parentRefs" => parent_refs },
    "extraEnv" => [{ "name" => "HTTPS_PROXY", "value" => proxy }]
  }
  values = settings.flat_map { |key, value| ["--set-json", "#{key}=#{value.to_json}"] }
  objects = render(chart, *existing_music, *values)
  app = container(objects)
  entries = app.fetch("env")
  env = entries.to_h { |entry| [entry.fetch("name"), entry] }
  equal(entries.size, env.size, "unique environment variable names")
  expected = {
    "BIND_ADDR" => "#{host}:#{port}", "RUST_LOG" => log_filter, "STATIC_DIR" => static_dir,
    "MUSIC_ROOT" => music_path, "DATABASE_URL" => "sqlite://#{sqlite_path}", "HTTPS_PROXY" => proxy,
    "JOB_HISTORY_RETENTION_DAYS" => "14", "FILE_BUSY_TIMEOUT_MINUTES" => "0", "CLEANUP_GRACE_HOURS" => "0"
  }
  provider_env.each { |provider, variable| expected[variable] = providers.fetch(provider).fetch("baseUrl") }
  expected.each { |variable, value| equal(value, env.fetch(variable)["value"], variable) }
  credentials.each_value do |variable, name, key|
    equal({ "name" => name, "key" => key }, env.fetch(variable).dig("valueFrom", "secretKeyRef"), variable)
  end
  equal({ "name" => "acoustid-auth", "key" => "user-key", "optional" => true },
    env.fetch("ACOUSTID_USER_KEY").dig("valueFrom", "secretKeyRef"), "custom AcoustID user key ref")

  equal("library-existing", claim(objects, music_path), "custom music mount")
  generated_claim(objects, File.dirname(sqlite_path), "1Gi")
  container_port = app.fetch("ports").first
  equal(port, container_port["containerPort"], "container port")
  service_port = resource(objects, "Service").fetch("spec").fetch("ports").first
  target_port = service_port.fetch("targetPort", service_port["port"])
  target_port = container_port["containerPort"] if target_port == container_port["name"]
  equal(port, target_port, "Service target port")
  backend = resource(objects, "HTTPRoute").dig("spec", "rules", 0, "backendRefs", 0)
  equal(port, backend["port"], "HTTPRoute port")
  service_backend(objects, backend["name"], backend["port"])
end

check("packaged chart uses the release app version and supports an image tag override") do
  Dir.mktmpdir("musicdrawer-helm-") do |directory|
    version = "2.3.4"
    app_version = "v#{version}"
    helm("package", chart, "--destination", directory, "--version", version, "--app-version", app_version)
    package = File.join(directory, "musicdrawer-#{version}.tgz")
    metadata = YAML.safe_load(helm("show", "chart", package))
    equal("musicdrawer", metadata["name"], "packaged chart name")
    equal(version, metadata["version"], "packaged chart version")
    equal(app_version, metadata["appVersion"], "packaged app version")
    objects = render(package, *existing_music)
    equal("#{image_repository}:#{app_version}", container(objects)["image"], "versioned image")
    equal("IfNotPresent", container(objects)["imagePullPolicy"], "versioned image pull policy")
    objects = render(package, *existing_music, "--set-string", "image.tag=custom-image")
    equal("#{image_repository}:custom-image", container(objects)["image"], "overridden image")
    equal("IfNotPresent", container(objects)["imagePullPolicy"], "overridden image pull policy")
  end
end

check("invalid storage, routing and provider values fail to render") do
  reject(chart, /music\.(existingClaim|create)/i)
  reject(chart, /music\.size/i, "--set", "music.create=true")
  reject(chart, /music\.(existingClaim|create)/i, *existing_music, "--set", "music.create=true", "--set-string", "music.size=64Gi")
  reject(chart, /music\.subPath/i, *existing_music, "--set-string", "music.subPath=collections/../audio")
  reject(chart, /database[.\/]type/i, *existing_music, "--set-string", "database.type=mysql")
  reject(chart, /database\.postgresql\.existingSecret/i, *existing_music, "--set-string", "database.type=postgresql")
  reject(chart, /ingress\.hosts/i, *existing_music, "--set", "ingress.enabled=true")
  reject(chart, /ingress[.\/]hosts/i, *existing_music, "--set", "ingress.enabled=true",
    "--set-json", 'ingress.hosts=[{"host":"music.example.test"}]')
  reject(chart, /httpRoute\.parentRefs/i, *existing_music, "--set", "httpRoute.enabled=true")
  reject(chart, /acoustid[.\/]userSecretKey/i, *existing_music, "--set-string", "providers.acoustid.userSecretKey=")
  reject(chart, /server[.\/]sourceCacheTtlDays/i, *existing_music, "--set", "server.sourceCacheTtlDays=-1")
  reject(chart, /server[.\/]sourceCacheTtlDays/i, *existing_music, "--set-json", "server.sourceCacheTtlDays=1.5")
  reject(chart, /server[.\/]cleanupGraceHours/i, *existing_music, "--set", "server.cleanupGraceHours=-1")
end
