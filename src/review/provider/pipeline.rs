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
}

#[derive(Clone, Copy)]
pub(crate) enum Action {
    Start,
    Restart,
    Cancel,
}

impl Client {
    pub(crate) fn connect(root: &Path) -> io::Result<Self> {
        let project = Project::discover(root)?;
        if project.forge != Forge::Gitlab {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Pipelines are available only for GitLab projects.",
            ));
        }
        let project = project.pinned()?;
        let endpoint = format!("projects/{}", encoded(&project.path));
        Ok(Self { project, endpoint })
    }

    pub(crate) fn scope(&self) -> String {
        self.project.identity()
    }

    pub(crate) fn pipelines(&self) -> io::Result<Vec<Pipeline>> {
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
        let endpoint = format!("{}/pipelines/{id}", self.endpoint);
        parse_pipeline(&self.project.api(&endpoint, "GET", None)?)
    }

    pub(crate) fn jobs(&self, pipeline: u64) -> io::Result<Vec<Job>> {
        let endpoint = format!("{}/pipelines/{pipeline}/jobs", self.endpoint);
        self.project
            .pages(&endpoint)?
            .iter()
            .map(parse_job)
            .collect()
    }

    pub(crate) fn log(&self, job: u64) -> io::Result<String> {
        let endpoint = format!("{}/jobs/{job}/trace", self.endpoint);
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
        job: u64,
        action: Action,
        variables: Vec<(String, String)>,
    ) -> io::Result<Job> {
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
    }

    pub(crate) fn download(
        &self,
        job: u64,
        artifact: &Artifact,
        directory: &Path,
    ) -> io::Result<PathBuf> {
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

fn display_field(value: &Value, field: &str) -> io::Result<String> {
    value[field]
        .as_str()
        .map(|text| text.chars().filter(|ch| !ch.is_control()).collect())
        .ok_or_else(|| io::Error::other(format!("GitLab response is missing {field}.")))
}

fn parse_pipeline(value: &Value) -> io::Result<Pipeline> {
    Ok(Pipeline {
        id: number(value, "id")?,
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

fn artifact_path(job: u64, filename: &str, directory: &Path) -> io::Result<PathBuf> {
    if filename.is_empty()
        || matches!(filename, "." | "..")
        || filename.contains(['/', '\\', ':'])
        || filename.chars().any(char::is_control)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "GitLab supplied an unsafe artifact filename.",
        ));
    }
    Ok(directory.join(format!("{job}-{filename}")))
}

#[cfg(test)]
mod tests {
    use super::*;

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
