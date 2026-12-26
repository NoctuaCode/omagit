use std::{cmp::Reverse, fs};

use serde_json::json;

use super::{Forge, Path, PathBuf, Project, Value, encoded, io, number};

#[derive(Clone)]
pub(crate) struct Client {
    project: Project,
    endpoint: String,
}

#[derive(Clone)]
pub(crate) struct Pipeline {
    pub id: u64,
    pub name: Option<String>,
    pub reference: String,
    pub status: String,
}

#[derive(Clone)]
pub(crate) struct Job {
    pub id: u64,
    pub name: String,
    pub status: String,
    pub artifacts: Vec<Artifact>,
}

#[derive(Clone)]
pub(crate) struct Artifact {
    pub filename: String,
    pub kind: &'static str,
    pub github_id: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Kind {
    #[default]
    Gitlab,
    Github,
}

#[derive(Clone, Copy)]
pub(crate) enum Action {
    Start,
    Restart,
    Cancel,
}

impl Project {
    pub(crate) fn ci_kind(&self) -> Kind {
        match self.forge {
            Forge::Gitlab => Kind::Gitlab,
            Forge::Github => Kind::Github,
        }
    }
}

impl Client {
    pub(crate) fn discover(root: &Path) -> io::Result<Self> {
        Self::for_project(Project::discover(root)?)
    }

    pub(crate) fn for_project(project: Project) -> io::Result<Self> {
        let endpoint = match project.forge {
            Forge::Gitlab => format!("projects/{}", encoded(&project.path)),
            Forge::Github => format!("{}/actions", project.github_repo()?),
        };
        Ok(Self { project, endpoint })
    }

    pub(crate) fn authenticate(self) -> io::Result<Self> {
        Ok(Self {
            project: self.project.pinned()?,
            endpoint: self.endpoint,
        })
    }

    pub(crate) fn kind(&self) -> Kind {
        self.project.ci_kind()
    }

    pub(crate) fn scope(&self) -> String {
        self.project.identity()
    }

    pub(crate) fn pipelines(&self) -> io::Result<Vec<Pipeline>> {
        if self.kind() == Kind::Github {
            return self
                .project
                .wrapped_pages(&format!("{}/runs", self.endpoint), "workflow_runs")?
                .iter()
                .map(parse_github_run)
                .collect();
        }
        let endpoint = format!("{}/pipelines", self.endpoint);
        let mut pipelines = self
            .project
            .pages(&endpoint)?
            .iter()
            .map(parse_pipeline)
            .collect::<io::Result<Vec<_>>>()?;
        // GitLab 17.0 added child pipelines as a separate source filter. Older servers
        // can reject or ignore the filter; neither should hide the regular pipelines.
        match self
            .project
            .pages(&format!("{endpoint}?source=parent_pipeline"))
        {
            Ok(children) => {
                for child in &children {
                    pipelines.push(parse_pipeline(child)?);
                }
                pipelines.sort_by_key(|pipeline| Reverse(pipeline.id));
                pipelines.dedup_by_key(|pipeline| pipeline.id);
            }
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {}
            Err(error) => return Err(error),
        }
        Ok(pipelines)
    }

    pub(crate) fn pipeline(&self, id: u64) -> io::Result<Pipeline> {
        let (resource, parse): (_, fn(&Value) -> io::Result<Pipeline>) = match self.kind() {
            Kind::Gitlab => ("pipelines", parse_pipeline),
            Kind::Github => ("runs", parse_github_run),
        };
        let endpoint = format!("{}/{resource}/{id}", self.endpoint);
        parse(&self.project.api(&endpoint, "GET", None)?)
    }

    pub(crate) fn jobs(&self, pipeline: u64) -> io::Result<Vec<Job>> {
        if self.kind() == Kind::Github {
            let endpoint = format!("{}/runs/{pipeline}/jobs?filter=latest", self.endpoint);
            return self
                .project
                .wrapped_pages(&endpoint, "jobs")?
                .iter()
                .map(parse_github_job)
                .collect();
        }
        let endpoint = format!("{}/pipelines/{pipeline}/jobs", self.endpoint);
        self.project
            .pages(&endpoint)?
            .iter()
            .map(parse_job)
            .collect()
    }

    pub(crate) fn run_artifacts(&self, run: u64) -> io::Result<Vec<Artifact>> {
        if self.kind() == Kind::Gitlab {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "GitLab artifacts belong to jobs, not pipelines.",
            ));
        }
        let endpoint = format!("{}/runs/{run}/artifacts", self.endpoint);
        github_artifacts(&self.project.wrapped_pages(&endpoint, "artifacts")?)
    }

    pub(crate) fn log(&self, job: u64) -> io::Result<String> {
        let resource = match self.kind() {
            Kind::Gitlab => "trace",
            Kind::Github => "logs",
        };
        let endpoint = format!("{}/jobs/{job}/{resource}", self.endpoint);
        match self.project.trace(&endpoint) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "No job log is available yet.",
            )),
            result => result,
        }
    }

    pub(crate) fn change(
        &self,
        run: u64,
        job: Option<u64>,
        action: Action,
        variables: Vec<(String, String)>,
    ) -> io::Result<Option<Job>> {
        if self.kind() == Kind::Github {
            let path = github_change_path(run, job, action)?;
            self.project.post(&format!("{}/{path}", self.endpoint))?;
            return Ok(None);
        }

        let job = require_job(job)?;
        let endpoint = format!("{}/jobs/{job}", self.endpoint);
        let (action, body) = match action {
            Action::Start => {
                let current = self.project.api(&endpoint, "GET", None)?;
                if current["status"].as_str() != Some("manual") {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Only a manual job can be started. Refresh its status and try again.",
                    ));
                }
                ("play", play_body(variables))
            }
            Action::Restart => ("retry", None),
            Action::Cancel => ("cancel", None),
        };
        parse_job(
            &self
                .project
                .api(&format!("{endpoint}/{action}"), "POST", body)?,
        )
        .map(Some)
    }

    pub(crate) fn download(
        &self,
        job_or_run: u64,
        artifact: &Artifact,
        directory: &Path,
    ) -> io::Result<PathBuf> {
        let (endpoint, path) = match self.kind() {
            Kind::Github => {
                let id = artifact.github_id.ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "Missing GitHub artifact ID.")
                })?;
                let path = artifact_path(
                    format_args!("{job_or_run}-{id}"),
                    &artifact.filename,
                    directory,
                )?;
                (format!("{}/artifacts/{id}/zip", self.endpoint), path)
            }
            Kind::Gitlab => {
                let job = job_or_run;
                let mut endpoint = format!("{}/jobs/{job}/artifacts", self.endpoint);
                let mut path = artifact_path(job, &artifact.filename, directory)?;
                if artifact.kind != "archive" {
                    // Older versions can ignore the query and return a ZIP instead of the report.
                    // https://docs.gitlab.com/api/job_artifacts/#download-job-artifacts-by-job-id
                    let reply = self.project.api("version", "GET", None)?;
                    if !supports_reports(reply["version"].as_str().unwrap_or_default()) {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "Direct report downloads require GitLab 19.4 or newer.",
                        ));
                    }
                    endpoint.push_str("?file_type=");
                    endpoint.push_str(artifact.kind);
                    path.set_file_name(format!("{job}-{}-{}", artifact.kind, artifact.filename));
                }
                (endpoint, path)
            }
        };
        let mut options = fs::File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        let result = self.project.artifact(&endpoint, &mut file);
        drop(file);
        if let Err(error) = result {
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        Ok(path)
    }
}

fn require_job(job: Option<u64>) -> io::Result<u64> {
    job.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Select a job first."))
}

fn github_change_path(run: u64, job: Option<u64>, action: Action) -> io::Result<String> {
    match action {
        Action::Start => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Starting individual jobs is not supported by GitHub Actions.",
        )),
        Action::Restart => Ok(format!("jobs/{}/rerun", require_job(job)?)),
        Action::Cancel => Ok(format!("runs/{run}/cancel")),
    }
}

fn parse_github_run(value: &Value) -> io::Result<Pipeline> {
    let name = ["name", "display_title"]
        .into_iter()
        .filter_map(|key| value[key].as_str().map(display_text))
        .find(|name| !name.trim().is_empty());
    Ok(Pipeline {
        id: number(value, "id")?,
        name,
        reference: display_text(value["head_branch"].as_str().unwrap_or_default()),
        status: github_status(value),
    })
}

fn parse_github_job(value: &Value) -> io::Result<Job> {
    Ok(Job {
        id: number(value, "id")?,
        name: value["name"]
            .as_str()
            .map(display_text)
            .ok_or_else(|| io::Error::other("GitHub job response is missing name."))?,
        status: github_status(value),
        artifacts: Vec::new(),
    })
}

fn github_status(value: &Value) -> String {
    let status = value["status"].as_str().unwrap_or_default();
    let effective = if status == "completed" {
        value["conclusion"].as_str().unwrap_or(status)
    } else {
        status
    };
    display_text(effective)
}

fn github_artifacts(values: &[Value]) -> io::Result<Vec<Artifact>> {
    values
        .iter()
        .filter(|value| value["expired"].as_bool() == Some(false))
        .map(|value| {
            let name = value["name"]
                .as_str()
                .filter(|name| !name.is_empty())
                .ok_or_else(|| io::Error::other("GitHub artifact response is missing name."))?;
            Ok(Artifact {
                filename: format!("{name}.zip"),
                kind: "archive",
                github_id: Some(number(value, "id")?),
            })
        })
        .collect()
}

fn play_body(variables: Vec<(String, String)>) -> Option<Value> {
    if variables.is_empty() {
        return None;
    }
    let attributes: Vec<_> = variables
        .into_iter()
        .map(|(key, value)| json!({ "key": key, "value": value }))
        .collect();
    Some(json!({ "job_variables_attributes": attributes }))
}

fn display_text(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_control()).collect()
}

fn display_field(value: &Value, field: &str) -> io::Result<String> {
    value[field]
        .as_str()
        .map(display_text)
        .ok_or_else(|| io::Error::other(format!("GitLab response is missing {field}.")))
}

fn parse_pipeline(value: &Value) -> io::Result<Pipeline> {
    Ok(Pipeline {
        id: number(value, "id")?,
        name: None,
        reference: display_field(value, "ref")?,
        status: display_field(value, "status")?,
    })
}

fn parse_job(value: &Value) -> io::Result<Job> {
    Ok(Job {
        id: number(value, "id")?,
        name: display_field(value, "name")?,
        status: display_field(value, "status")?,
        artifacts: artifacts(value),
    })
}

fn artifacts(job: &Value) -> Vec<Artifact> {
    const TYPES: &[&str] = &[
        "archive",
        "accessibility",
        "api_fuzzing",
        "browser_performance",
        "cluster_image_scanning",
        "cobertura",
        "codequality",
        "container_scanning",
        "cyclonedx",
        "dast",
        "dependency_scanning",
        "dotenv",
        "jacoco",
        "junit",
        "license_scanning",
        "load_performance",
        "lsif",
        "metrics",
        "performance",
        "requirements",
        "requirements_v2",
        "sarif",
        "sast",
        "secret_detection",
    ];
    let mut artifacts: Vec<_> = job["artifacts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|file| {
            let kind = file["file_type"].as_str()?;
            let kind = TYPES.iter().copied().find(|&allowed| allowed == kind)?;
            let filename = file["filename"].as_str().filter(|name| !name.is_empty())?;
            Some(Artifact {
                filename: filename.into(),
                kind,
                github_id: None,
            })
        })
        .collect();
    if let Some(index) = artifacts
        .iter()
        .position(|artifact| artifact.kind == "archive")
    {
        artifacts[..=index].rotate_right(1);
    } else if let Some(filename) = job["artifacts_file"]["filename"]
        .as_str()
        .filter(|name| !name.is_empty())
    {
        artifacts.insert(
            0,
            Artifact {
                filename: filename.into(),
                kind: "archive",
                github_id: None,
            },
        );
    }
    artifacts
}

fn supports_reports(version: &str) -> bool {
    let mut parts = version.split('.');
    let major = parts.next().and_then(|part| part.parse::<u32>().ok());
    let minor = parts.next().and_then(|part| part.parse::<u32>().ok());
    major.zip(minor).is_some_and(|version| version >= (19, 4))
}

fn artifact_path(
    prefix: impl std::fmt::Display,
    filename: &str,
    directory: &Path,
) -> io::Result<PathBuf> {
    if filename.is_empty()
        || matches!(filename, "." | "..")
        || filename.contains(['/', '\\', ':'])
        || filename.chars().any(char::is_control)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "The server supplied an unsafe artifact filename.",
        ));
    }
    Ok(directory.join(format!("{prefix}-{filename}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_runs_show_names_and_branch_separately_from_terminal_conclusions() {
        let mut response = json!({
            "id": 17,
            "name": "Build and test",
            "display_title": "Fix packaging",
            "head_branch": "release/v2",
            "status": "completed",
            "conclusion": "failure",
        });
        let run = parse_github_run(&response).unwrap();
        assert_eq!(run.id, 17);
        assert_eq!(run.name.as_deref(), Some("Build and test"));
        assert_eq!(run.reference, "release/v2");
        assert_eq!(run.status, "failure");

        response["name"] = Value::Null;
        response["head_branch"] = Value::Null;
        response["status"] = json!("in_progress");
        let run = parse_github_run(&response).unwrap();
        assert_eq!(run.name.as_deref(), Some("Fix packaging"));
        assert!(run.reference.is_empty());
        assert_eq!(run.status, "in_progress");

        let pipeline = parse_pipeline(
            &json!({"id": 17, "name": "ignored", "ref": "main", "status": "failed"}),
        )
        .unwrap();
        assert!(pipeline.name.is_none());
        assert_eq!(pipeline.status, "failed");
    }

    #[test]
    fn github_jobs_only_use_conclusions_when_completed() {
        let mut response = json!({
            "id": 24,
            "name": "Test on Linux",
            "status": "queued",
            "conclusion": null,
            "artifacts": [{"file_type": "archive", "filename": "wrong-scope.zip"}],
        });
        let job = parse_github_job(&response).unwrap();
        assert_eq!(job.status, "queued");
        assert!(job.artifacts.is_empty());

        response["status"] = json!("completed");
        assert_eq!(parse_github_job(&response).unwrap().status, "completed");
        response["conclusion"] = json!("cancelled");
        assert_eq!(parse_github_job(&response).unwrap().status, "cancelled");
    }

    #[test]
    fn run_artifacts_keep_live_archive_ids_even_when_names_match() {
        let artifacts = github_artifacts(&[
            json!({"id": 4, "name": "build", "expired": true}),
            json!({"id": 5, "name": "build", "expired": false}),
            json!({"id": 6, "name": "build", "expired": false}),
        ])
        .unwrap();
        assert_eq!(
            artifacts
                .iter()
                .map(|artifact| (artifact.github_id, artifact.filename.as_str()))
                .collect::<Vec<_>>(),
            [(Some(5), "build.zip"), (Some(6), "build.zip")]
        );
    }

    #[test]
    fn github_cancels_runs_but_reruns_jobs() {
        assert_eq!(
            github_change_path(17, Some(24), Action::Cancel).unwrap(),
            "runs/17/cancel"
        );
        assert_eq!(
            github_change_path(17, None, Action::Cancel).unwrap(),
            "runs/17/cancel"
        );
        assert_eq!(
            github_change_path(17, Some(24), Action::Restart).unwrap(),
            "jobs/24/rerun"
        );
        assert_eq!(
            github_change_path(17, None, Action::Restart)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            github_change_path(17, Some(24), Action::Start)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn pipeline_artifacts_include_reports_without_an_archive_but_exclude_internal_files() {
        let job = json!({ "artifacts": [
            { "file_type": "junit", "filename": "results.xml.gz" },
            { "file_type": "metadata", "filename": "metadata.gz" },
            { "file_type": "trace", "filename": "job.log" },
        ] });
        let reports = artifacts(&job);
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].kind, "junit");
        assert_eq!(reports[0].filename, "results.xml.gz");
        assert_eq!(reports[0].github_id, None);
        assert!(!supports_reports("19.3.5-ee"));
        assert!(supports_reports("19.4.0-ee"));
        assert!(supports_reports("20.0.0"));
    }

    #[test]
    fn artifacts_are_scoped_to_a_job_and_cannot_escape_the_download_directory() {
        let directory = Path::new("downloads");
        for name in [
            "",
            ".",
            "..",
            "../secret",
            "foo/bar",
            "..\\secret",
            "/tmp/archive.zip",
            "C:tmp.zip",
            "bad\n.zip",
        ] {
            assert_eq!(
                artifact_path(42, name, directory).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(
            artifact_path(42, "build.zip", directory).unwrap(),
            directory.join("42-build.zip")
        );
        assert_ne!(
            artifact_path(42, "build.zip", directory).unwrap(),
            artifact_path(43, "build.zip", directory).unwrap()
        );
    }

    #[test]
    fn manual_job_variables_preserve_arbitrary_values_in_the_gitlab_request_shape() {
        let value = "with \"quotes\"\nsecond=line";
        assert_eq!(
            play_body(vec![
                ("DEPLOY_NOTE".into(), value.into()),
                ("EMPTY".into(), String::new())
            ]),
            Some(json!({ "job_variables_attributes": [
                { "key": "DEPLOY_NOTE", "value": value },
                { "key": "EMPTY", "value": "" },
            ] }))
        );
    }
}
