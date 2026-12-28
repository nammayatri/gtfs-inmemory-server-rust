// The GIMS image: this branch's code on a GTFS data image the Nandi job made
// (nandi's Jenkinsfile, stage "GTFS Data Image"; nandi's docs/RELEASE.md). It is
// tagged <data>-<gims>, the data image's Nandi commit and this commit, so every
// (data, code) pair is its own tag - the tag a release names. GIMS is released
// in system-control-centre; with sccRelease this job does it itself, after the push
// (stage Release GIMS in system-control-centre), and the Nandi job starts it that way
// once Nandi is out (its sccReleaseGims).
//
// dataImage: the Nandi commit whose data image to build on, or `latest`. Left
// empty - as it is when a push starts the job - nothing is built.
//
// codeFrom: which GIMS code to build. Empty: this checkout's. `running`: the commit
// of the version system-control-centre runs now, so a data release carries no new
// GIMS code. Or a commit.

// ------------------------------------------------------------------ where the image goes
//
// The targetEnv and targetCloud parameters choose the registries, as in the
// Nandi job:
//
//   GCP sandbox  asia-south1-docker.pkg.dev/ny-sandbox/<repo>/<repo>   gcp-sa-key
//   GCP prod     asia-south1-docker.pkg.dev/ny-prod/<repo>/<repo>      gcp-sa-key-prod
//   AWS sandbox  463356420488.dkr.ecr.ap-south-1.amazonaws.com/<repo>   (beckn-uat)
//   AWS prod     147728078333.dkr.ecr.ap-south-1.amazonaws.com/<repo>   (kurukshetra)

def addTarget(List targets, String target) {
  if (!targets.contains(target)) {
    targets.add(target)
  }
}

// Every registry this build pushes to, as "<cloud>:<env>".
def pushTargets() {
  List targets = []
  List envs = params.targetEnv == 'both' ? ['sandbox', 'prod'] : [params.targetEnv as String]
  List clouds = params.targetCloud == 'both' ? ['GCP', 'AWS'] : [params.targetCloud as String]
  for (String e : envs) {
    for (String c : clouds) {
      addTarget(targets, c + ':' + e)
    }
  }
  return targets
}

def registryFor(String target) {
  def parts = target.split(':')
  def isSandbox = parts[1] == 'sandbox'
  if (parts[0] == 'GCP') {
    return [gcp: true, host: 'asia-south1-docker.pkg.dev', project: isSandbox ? 'ny-sandbox' : 'ny-prod',
            credentialsId: isSandbox ? 'gcp-sa-key' : 'gcp-sa-key-prod']
  }
  def account = isSandbox ? env.AWS_SANDBOX_ACCOUNT : env.AWS_PROD_ACCOUNT
  return [gcp: false, host: "${account}.dkr.ecr.ap-south-1.amazonaws.com".toString()]
}

def imageRef(Map reg, String repo, String tag) {
  return reg.gcp ? "${reg.host}/${reg.project}/${repo}/${repo}:${tag}".toString() : "${reg.host}/${repo}:${tag}".toString()
}

def registryLogin(Map reg) {
  if (reg.gcp) {
    withCredentials([file(credentialsId: reg.credentialsId, variable: 'GCP_KEY_FILE')]) {
      sh 'cat $GCP_KEY_FILE | docker login -u _json_key --password-stdin https://asia-south1-docker.pkg.dev'
    }
  } else {
    sh "aws ecr get-login-password --region ap-south-1 | docker login --username AWS --password-stdin ${reg.host}"
  }
}

// Push the local image `localImage` as <repo>:<tag> to every push target. The
// local tag can vanish between two pushes (node image GC under disk pressure);
// it is then pulled back from the first registry it reached.
def pushEverywhere(String localImage, String repo, String tag) {
  Map first = null
  for (String target : pushTargets()) {
    def reg = registryFor(target)
    def ref = imageRef(reg, repo, tag)
    def src = localImage
    if (sh(script: "docker image inspect ${localImage} > /dev/null 2>&1", returnStatus: true) != 0) {
      if (first == null) {
        error "Local image ${localImage} is gone before it was pushed anywhere (${repo}:${tag})"
      }
      echo "Local image ${localImage} is gone - pulling ${first.ref} back to tag from."
      registryLogin(first.reg)
      sh "docker pull ${first.ref}"
      src = first.ref
    }
    registryLogin(reg)
    sh "docker tag ${src} ${ref}"
    sh "docker push ${ref}"
    echo "Pushed ${ref}"
    if (first == null) {
      first = [reg: reg, ref: ref]
    }
  }
}

pipeline {
  agent {
    kubernetes {
      label 'dind-agent'
    }
  }

  options {
    // one build at a time: the push relies on the local tag the build left
    disableConcurrentBuilds()
  }

  parameters {
    string(
      name: 'dataImage',
      defaultValue: '',
      description: 'The Nandi commit whose GTFS data image to build on (e.g. ae603a: gtfs-routes-service-rust:ae603a-data in ECR 147728078333, from a Nandi build with buildGimsData), or latest for the newest one there. Empty: nothing is built.'
    )
    string(
      name: 'codeFrom',
      defaultValue: '',
      description: 'The GIMS code to build on the data image: empty for this checkout, running for the commit of the version system-control-centre runs now (a data-only release: no new GIMS code), or a commit. running reads SCC as the CI user (scc-nandi-ci-prod).'
    )
    choice(
      name: 'targetEnv',
      choices: ['sandbox', 'prod', 'both'],
      description: 'Push the image for sandbox (master), prod, or both.'
    )
    choice(
      name: 'targetCloud',
      choices: ['GCP', 'AWS', 'both'],
      description: 'Push to GCP Artifact Registry (ny-sandbox / ny-prod), AWS ECR (463356420488 sandbox / 147728078333 prod), or both.'
    )
    booleanParam(
      name: 'sccRelease',
      defaultValue: false,
      description: 'After the push, sign in to system-control-centre as the CI user, create the BECKN_GTFS_INMEMORY_DATA_SERVER release in app group GIMS approved (4 pods), and wait for it to COMPLETE. Prod only: needs targetEnv prod or both, and targetCloud GCP or both.'
    )
  }

  environment {
    AWS_SANDBOX_ACCOUNT = '463356420488'
    AWS_PROD_ACCOUNT = '147728078333'
    IMAGE_NAME = 'gtfs-routes-service-rust'
    // Prod's system-control-centre, which releases GIMS in GKE prod
    SCC_URL = 'http://scc-backend.autopilot.svc.cluster.local'
  }

  stages {
    stage('Initialize') {
      steps {
        script {
          env.LAST_COMMIT_HASH = sh(script: "git rev-parse HEAD", returnStdout: true).trim().substring(0, 6)
          def data = (params.dataImage ?: '').trim()
          if (!data) {
            env.BUILD_GIMS = 'false'
            currentBuild.description = 'nothing built: no dataImage'
            echo "No dataImage given, so nothing is built. Run the job with dataImage = the Nandi commit whose data image to build on, or latest."
            return
          }
          if (params.sccRelease) {
            // the release names the prod GKE image, so that is what must be pushed
            if (!['prod', 'both'].contains(params.targetEnv) || !['GCP', 'both'].contains(params.targetCloud)) {
              error "sccRelease releases the prod GCP image: targetEnv must be prod or both and targetCloud GCP or both, not ${params.targetEnv}/${params.targetCloud}"
            }
            if (env.BRANCH_NAME != 'main') {
              error "sccRelease releases prod from main only, not ${env.BRANCH_NAME}"
            }
          }
          // The release script runs from a copy: the commit checked out below may
          // be older than the script.
          def tmp = "${env.WORKSPACE}@tmp/gims-release"
          env.SCC_RELEASE_PY = "${tmp}/scc_release.py"
          sh "rm -rf '${tmp}' && mkdir -p '${tmp}' && cp scripts/jenkins/scc_release.py scripts/jenkins/running_version.py '${tmp}/'"
          def codeFrom = (params.codeFrom ?: '').trim()
          if (codeFrom) {
            if (codeFrom == 'running') {
              withCredentials([usernamePassword(credentialsId: 'scc-nandi-ci-prod', usernameVariable: 'SCC_USER', passwordVariable: 'SCC_PASS')]) {
                def out = sh(script: "python3 '${tmp}/running_version.py' --app-group GIMS --service BECKN_GTFS_INMEMORY_DATA_SERVER", returnStdout: true)
                codeFrom = out.readLines().find { it.startsWith('CODE_COMMIT=') }.minus('CODE_COMMIT=').trim()
                echo "codeFrom=running: ${out.readLines().find { it.startsWith('VERSION=') }}"
              }
            }
            if (!(codeFrom ==~ /[0-9a-f]{6,40}/)) {
              error "codeFrom must be running or a commit, not '${codeFrom}'."
            }
            sh "git cat-file -e '${codeFrom}^{commit}' 2>/dev/null || git fetch --quiet origin '${codeFrom}'"
            sh "git checkout --quiet --detach '${codeFrom}'"
            env.LAST_COMMIT_HASH = sh(script: "git rev-parse HEAD", returnStdout: true).trim().substring(0, 6)
          }
          // the data images live in the GIMS repo of ECR 147728078333
          def ecrHost = "${env.AWS_PROD_ACCOUNT}.dkr.ecr.ap-south-1.amazonaws.com"
          sh "aws ecr get-login-password --region ap-south-1 | docker login --username AWS --password-stdin ${ecrHost}"
          if (data == 'latest') {
            data = sh(
              script: """aws ecr describe-images --region ap-south-1 --registry-id ${env.AWS_PROD_ACCOUNT} --repository-name ${env.IMAGE_NAME} --filter tagStatus=TAGGED --output json | python3 -c 'import json, sys; tags = [(i["imagePushedAt"], t) for i in json.load(sys.stdin)["imageDetails"] for t in i.get("imageTags", []) if t.endswith("-data")]; print(max(tags)[1][:-len("-data")] if tags else "")'""",
              returnStdout: true
            ).trim()
            if (!data) {
              error "There is no *-data image in ECR ${env.AWS_PROD_ACCOUNT}/${env.IMAGE_NAME}: build one with the Nandi job (buildGimsData)."
            }
            echo "latest data image: ${data}"
          }
          if (!(data ==~ /[0-9a-f]{6,40}/)) {
            error "dataImage must be a Nandi commit (e.g. ae603a) or latest, not '${data}'."
          }
          env.DATA_IMAGE = "${ecrHost}/${env.IMAGE_NAME}:${data}-data"
          env.IMAGE_TAG = "${data}-${env.LAST_COMMIT_HASH}"
          env.BUILD_GIMS = 'true'
          def targets = pushTargets()
          echo "GIMS ${env.LAST_COMMIT_HASH} on ${env.DATA_IMAGE}, as ${env.IMAGE_NAME}:${env.IMAGE_TAG}, to ${targets.join(', ')}"
          currentBuild.description = "${env.IMAGE_TAG} -> ${targets.join(', ')}"
        }
      }
    }

    stage('Build') {
      when {
        expression { return env.BUILD_GIMS == 'true' }
      }
      steps {
        script {
          // reclaim disk, never an image from a build still in flight
          sh 'docker system prune -af --filter "until=24h"'
          if (sh(script: "docker pull ${env.DATA_IMAGE}", returnStatus: true) != 0) {
            error "No data image ${env.DATA_IMAGE}: build it with the Nandi job (buildGimsData) on that commit first."
          }
          sh "docker build --build-arg DATA_IMAGE=${env.DATA_IMAGE} -t ${env.IMAGE_NAME}:${env.IMAGE_TAG} ."
        }
      }
    }

    stage('Push') {
      when {
        expression { return env.BUILD_GIMS == 'true' }
      }
      steps {
        script {
          pushEverywhere("${env.IMAGE_NAME}:${env.IMAGE_TAG}", env.IMAGE_NAME, env.IMAGE_TAG)
          echo "GIMS image ${env.IMAGE_NAME}:${env.IMAGE_TAG} pushed to ${pushTargets().join(', ')}."
        }
      }
    }

    // sccRelease: GIMS to prod through system-control-centre, with the CI user.
    // scripts/jenkins/scc_release.py signs in, creates the release (app group GIMS,
    // a scheduler, 4 pods like every prod release of it), approves it, polls until
    // SCC says COMPLETED and signs out. The version is the <data>-<gims> tag itself
    // (ffa048-ff4870), which is also the image: a new Nandi data image under the same
    // GIMS commit is a new release. The GIMS commit alone (ff4870) would be "already
    // running" and release nothing.
    stage('Release GIMS in system-control-centre') {
      when {
        expression { return env.BUILD_GIMS == 'true' && params.sccRelease }
      }
      steps {
        timeout(time: 120, unit: 'MINUTES') {
          script {
            withCredentials([usernamePassword(credentialsId: 'scc-nandi-ci-prod', usernameVariable: 'SCC_USER', passwordVariable: 'SCC_PASS')]) {
              sh '''
                set -eu
                date_tag=$(date +%Y.%m.%d)
                python3 "$SCC_RELEASE_PY" --app-group GIMS --service BECKN_GTFS_INMEMORY_DATA_SERVER --env PROD \
                  --tracker-type BackendScheduler --pods 4 \
                  --version "$IMAGE_TAG" --image "$IMAGE_TAG" --release-tag "GIMS_${date_tag}_${IMAGE_TAG}_PROD" \
                  --release-manager automatic-from-jenkins \
                  --note "GIMS $LAST_COMMIT_HASH on Nandi data ${IMAGE_TAG%-*}" --pre-approve --suffix-on-conflict
              '''
            }
          }
        }
      }
    }
  }
}
