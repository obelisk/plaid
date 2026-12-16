use std::fmt::Display;

use serde::{Deserialize, Serialize};

use crate::{
    github::{
        CreateOrUpdateFileRequest, FetchFileCustomMediaType, FetchFileRequest, GithubApiWrapper,
        RepositoryCollaborator, RepositoryCollaboratorPermission, RepositoryCustomProperty,
        RepositoryInvitation, RepositoryInvitationPermission, SbomResponse,
    },
    PlaidFunctionError,
};

#[derive(Deserialize, Serialize)]
pub struct RemoveUserFromRepoParams {
    pub user: String,
    pub repo: String,
}

#[deprecated(
    note = "This function is deprecated and will be removed soon. Please use remove_user_from_repo_detailed instead."
)]
pub fn remove_user_from_repo(client_id: impl Display, repo: &str, user: &str) -> Result<(), i32> {
    remove_user_from_repo_detailed(client_id, repo, user).map_err(|_| -4)
}

/// Remove a user from a repo
/// ## Arguments
///
/// * `client_id` - Selects which configured GitHub client to use (supports multiple clients).
/// * `repo` - The repo to remove the user from
/// * `user` - The user to remove from `repo`
pub fn remove_user_from_repo_detailed(
    client_id: impl Display,
    repo: &str,
    user: &str,
) -> Result<(), PlaidFunctionError> {
    extern "C" {
        new_host_function!(github, remove_user_from_repo);
    }

    let params = RemoveUserFromRepoParams {
        user: user.to_string(),
        repo: repo.to_string(),
    };

    let wrapper = GithubApiWrapper {
        client_id: client_id.to_string(),
        params,
    };

    let params = serde_json::to_string(&wrapper).unwrap();
    let res = unsafe {
        github_remove_user_from_repo(params.as_bytes().as_ptr(), params.as_bytes().len())
    };

    // There was an error with the Plaid system. Maybe the API is not
    // configured.
    if res < 0 {
        return Err(res.into());
    }

    Ok(())
}

#[derive(Deserialize, Serialize)]
pub struct AddUserToRepoParams {
    pub user: String,
    pub repo: String,
    pub permission: Option<String>,
}

#[deprecated(
    note = "This function is deprecated and will be removed soon. Please use add_user_to_repo_detailed instead."
)]
pub fn add_user_to_repo(
    client_id: impl Display,
    repo: &str,
    user: &str,
    permission: Option<&str>,
) -> Result<(), i32> {
    add_user_to_repo_detailed(client_id, repo, user, permission).map_err(|_| -4)
}

/// Add a user to a repo
/// ## Arguments
///
/// * `client_id` - Selects which configured GitHub client to use (supports multiple clients).
/// * `repo` - The repo to add the user to
/// * `user` - The user to add to `repo`
pub fn add_user_to_repo_detailed(
    client_id: impl Display,
    repo: &str,
    user: &str,
    permission: Option<&str>,
) -> Result<(), PlaidFunctionError> {
    extern "C" {
        new_host_function!(github, add_user_to_repo);
    }

    let params = AddUserToRepoParams {
        user: user.to_string(),
        repo: repo.to_string(),
        permission: permission.map(|p| p.to_string()),
    };

    let wrapper = GithubApiWrapper {
        client_id: client_id.to_string(),
        params,
    };

    let params = serde_json::to_string(&wrapper).unwrap();
    let res =
        unsafe { github_add_user_to_repo(params.as_bytes().as_ptr(), params.as_bytes().len()) };

    // There was an error with the Plaid system. Maybe the API is not
    // configured.
    if res < 0 {
        return Err(res.into());
    }

    Ok(())
}

#[derive(Deserialize, Serialize)]
pub struct GetRepoCollaboratorsParams {
    pub owner: String,
    pub repo: String,
    pub per_page: Option<u8>,
    pub page: Option<u16>,
    pub affiliation: Option<String>,
}

/// DEPRECATED - DO NOT USE. Instead, use get_all_repository_collaborators
/// Get first 30 collaborators on a repository
/// ## Arguments
///
/// * `client_id` - Selects which configured GitHub client to use (supports multiple clients).
/// * `owner` - The account owner of the repository. The name is not case sensitive.
/// * `repo` - The name of the repository without the .git extension. The name is not case sensitive.
#[deprecated(
    note = "This function is deprecated and will be removed soon. Please use get_all_repository_collaborators instead."
)]
pub fn get_repository_collaborators(
    client_id: impl Display,
    owner: impl Display,
    repo: impl Display,
) -> Result<String, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(github, get_repository_collaborators);
    }
    let params = GetRepoCollaboratorsParams {
        owner: owner.to_string(),
        repo: repo.to_string(),
        per_page: None,
        page: None,
        affiliation: None,
    };

    let wrapper = GithubApiWrapper {
        client_id: client_id.to_string(),
        params,
    };

    let request = serde_json::to_string(&wrapper).unwrap();

    const RETURN_BUFFER_SIZE: usize = 1024 * 1024; // 1 MiB
    let mut return_buffer = vec![0; RETURN_BUFFER_SIZE];

    let res = unsafe {
        github_get_repository_collaborators(
            request.as_bytes().as_ptr(),
            request.as_bytes().len(),
            return_buffer.as_mut_ptr(),
            RETURN_BUFFER_SIZE,
        )
    };

    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);
    // This should be safe because unless the Plaid runtime is expressly trying
    // to mess with us, this came from a String in the API module.
    Ok(String::from_utf8(return_buffer).unwrap())
}

/// Get all collaborators on a repository.
/// ## Arguments
///
/// * `client_id` - Selects which configured GitHub client to use (supports multiple clients).
/// * `owner` - The account owner of the repository. The name is not case sensitive.
/// * `repo` - The name of the repository without the .git extension. The name is not case sensitive.
pub fn get_all_repository_collaborators(
    client_id: impl Display,
    owner: impl Display,
    repo: impl Display,
) -> Result<Vec<RepositoryCollaborator>, PlaidFunctionError> {
    get_all_repository_collaborators_detailed(client_id, owner, repo, None)
}

/// Get all collaborators on a repository with direct access.
/// ## Arguments
///
/// * `client_id` - Selects which configured GitHub client to use (supports multiple clients).
/// * `owner` - The account owner of the repository. The name is not case sensitive.
/// * `repo` - The name of the repository without the .git extension. The name is not case sensitive.
pub fn get_all_repository_collaborators_direct_access(
    client_id: impl Display,
    owner: impl Display,
    repo: impl Display,
) -> Result<Vec<RepositoryCollaborator>, PlaidFunctionError> {
    get_all_repository_collaborators_detailed(client_id, owner, repo, Some("direct"))
}

/// Get all collaborators on a repository with affiliation filter.
/// ## Arguments
///
/// * `client_id` - Selects which configured GitHub client to use (supports multiple clients).
/// * `owner` - The account owner of the repository. The name is not case sensitive.
/// * `repo` - The name of the repository without the .git extension. The name is not case sensitive.
/// * `affiliation` - Affiliation filter for collaborators (e.g., "direct").
pub fn get_all_repository_collaborators_detailed(
    client_id: impl Display,
    owner: impl Display,
    repo: impl Display,
    affiliation: Option<&str>,
) -> Result<Vec<RepositoryCollaborator>, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(github, get_repository_collaborators);
    }

    let mut collaborators = Vec::<RepositoryCollaborator>::new();
    let mut page = 0;

    const RETURN_BUFFER_SIZE: usize = 1024 * 1024; // 1 MiB

    loop {
        page += 1;

        let params = GetRepoCollaboratorsParams {
            owner: owner.to_string(),
            repo: repo.to_string(),
            per_page: None,
            page: Some(page),
            affiliation: affiliation.map(|a| a.to_string()),
        };

        let wrapper = GithubApiWrapper {
            client_id: client_id.to_string(),
            params,
        };

        let request = serde_json::to_string(&wrapper).unwrap();

        let mut return_buffer = vec![0; RETURN_BUFFER_SIZE];

        let res = unsafe {
            github_get_repository_collaborators(
                request.as_bytes().as_ptr(),
                request.as_bytes().len(),
                return_buffer.as_mut_ptr(),
                RETURN_BUFFER_SIZE,
            )
        };

        if res < 0 {
            return Err(res.into());
        }

        return_buffer.truncate(res as usize);
        // This should be safe because unless the Plaid runtime is expressly trying
        // to mess with us, this came from a String in the API module.
        let this_page = String::from_utf8(return_buffer).unwrap();
        if this_page == "[]" {
            break;
        }
        collaborators.extend(
            serde_json::from_str::<Vec<RepositoryCollaborator>>(&this_page)
                .map_err(|_| PlaidFunctionError::InternalApiError)?,
        );
    }

    Ok(collaborators)
}

/// Parameters sent to the runtime when checking a repository collaborator or
/// getting their permissions.
#[derive(Deserialize, Serialize)]
pub struct RepoCollaboratorParams {
    /// The account owner of the repository. The name is not case sensitive.
    pub owner: String,
    /// The name of the repository without the .git extension. The name is not case sensitive.
    pub repo: String,
    /// The GitHub username of the collaborator.
    pub user: String,
}

/// Check whether a user is a collaborator on a repository.
///
/// For organization-owned repositories, GitHub counts as collaborators not only outside
/// collaborators, but also organization members with access through direct grants, team
/// memberships or default organization permissions, as well as organization owners.
///
/// A `false` result can also mean the repository or user does not exist, or is not
/// visible to the configured GitHub client. Use `get_repo_collaborator_permission` when
/// that distinction matters, as it returns an error in those cases.
///
/// Bot logins such as `dependabot[bot]` are not valid usernames here and return an error.
///
/// See https://docs.github.com/en/rest/collaborators/collaborators?apiVersion=2026-03-10#check-if-a-user-is-a-repository-collaborator
///
/// ## Arguments
/// * `client_id` - Selects which configured GitHub client to use (supports multiple clients).
/// * `owner` - The account owner of the repository. The name is not case sensitive.
/// * `repo` - The name of the repository without the .git extension. The name is not case sensitive.
/// * `user` - The GitHub username to check.
///
/// ## Returns
/// * `Ok(true)` if the user is a collaborator, `Ok(false)` if they are not, or
/// * `Err(PlaidFunctionError)` if the request fails.
pub fn check_repo_collaborator(
    client_id: impl Display,
    owner: impl Display,
    repo: impl Display,
    user: impl Display,
) -> Result<bool, PlaidFunctionError> {
    extern "C" {
        new_host_function!(github, check_repo_collaborator);
    }

    let params = RepoCollaboratorParams {
        owner: owner.to_string(),
        repo: repo.to_string(),
        user: user.to_string(),
    };

    let wrapper = GithubApiWrapper {
        client_id: client_id.to_string(),
        params,
    };

    let request = serde_json::to_string(&wrapper).unwrap(); // safe unwrap
    let res = unsafe {
        github_check_repo_collaborator(request.as_bytes().as_ptr(), request.as_bytes().len())
    };

    if res < 0 {
        return Err(res.into());
    }

    Ok(res != 0)
}

/// Get a user's calculated permission and role on a repository.
///
/// Bot logins such as `dependabot[bot]` are not valid usernames here and return an error.
///
/// See https://docs.github.com/en/rest/collaborators/collaborators?apiVersion=2026-03-10#get-repository-permissions-for-a-user
///
/// ## Arguments
/// * `client_id` - Selects which configured GitHub client to use (supports multiple clients).
/// * `owner` - The account owner of the repository. The name is not case sensitive.
/// * `repo` - The name of the repository without the .git extension. The name is not case sensitive.
/// * `user` - The GitHub username whose permissions should be retrieved.
///
/// ## Returns
/// * `Ok(RepositoryCollaboratorPermission)` with the user's permission and role, or
/// * `Err(PlaidFunctionError)` if the request fails.
pub fn get_repo_collaborator_permission(
    client_id: impl Display,
    owner: impl Display,
    repo: impl Display,
    user: impl Display,
) -> Result<RepositoryCollaboratorPermission, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(github, get_repo_collaborator_permission);
    }

    let params = RepoCollaboratorParams {
        owner: owner.to_string(),
        repo: repo.to_string(),
        user: user.to_string(),
    };

    let wrapper = GithubApiWrapper {
        client_id: client_id.to_string(),
        params,
    };

    let request = serde_json::to_string(&wrapper).unwrap(); // safe unwrap

    // A collaborator permission response is small, so 64 KiB is sufficient.
    const RETURN_BUFFER_SIZE: usize = 64 * 1024; // 64 KiB
    let mut return_buffer = vec![0; RETURN_BUFFER_SIZE];

    let res = unsafe {
        github_get_repo_collaborator_permission(
            request.as_bytes().as_ptr(),
            request.as_bytes().len(),
            return_buffer.as_mut_ptr(),
            RETURN_BUFFER_SIZE,
        )
    };

    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);
    // This should be safe because unless the Plaid runtime is expressly trying
    // to mess with us, this came from a String in the API module.
    let response = String::from_utf8(return_buffer).unwrap();
    serde_json::from_str::<RepositoryCollaboratorPermission>(&response)
        .map_err(|_| PlaidFunctionError::InternalApiError)
}

/// Parameters sent to the runtime when listing a repository's pending invitations.
#[derive(Deserialize, Serialize)]
pub struct GetRepoInvitationsParams {
    /// The account owner of the repository. The name is not case sensitive.
    pub owner: String,
    /// The name of the repository without the .git extension. The name is not case sensitive.
    pub repo: String,
    /// The number of results per page (default=30, max=100).
    pub per_page: Option<u8>,
    /// The page of results to return (default=1).
    pub page: Option<u16>,
}

/// Get all pending invitations on a repository.
///
/// See https://docs.github.com/en/rest/collaborators/invitations?apiVersion=2026-03-10#list-repository-invitations
///
/// ## Arguments
/// * `client_id` - Selects which configured GitHub client to use (supports multiple clients).
/// * `owner` - The account owner of the repository. The name is not case sensitive.
/// * `repo` - The name of the repository without the .git extension. The name is not case sensitive.
///
/// ## Returns
/// * `Ok(Vec<RepositoryInvitation>)` with all pending invitations, or
/// * `Err(PlaidFunctionError)` if the request fails.
pub fn get_repo_invitations(
    client_id: impl Display,
    owner: impl Display,
    repo: impl Display,
) -> Result<Vec<RepositoryInvitation>, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(github, get_repo_invitations);
    }

    let mut invitations = Vec::<RepositoryInvitation>::new();
    let mut page = 0;

    const RETURN_BUFFER_SIZE: usize = 1024 * 1024; // 1 MiB

    loop {
        page += 1;

        let params = GetRepoInvitationsParams {
            owner: owner.to_string(),
            repo: repo.to_string(),
            per_page: None,
            page: Some(page),
        };

        let wrapper = GithubApiWrapper {
            client_id: client_id.to_string(),
            params,
        };

        let request = serde_json::to_string(&wrapper).unwrap(); // safe unwrap

        let mut return_buffer = vec![0; RETURN_BUFFER_SIZE];

        let res = unsafe {
            github_get_repo_invitations(
                request.as_bytes().as_ptr(),
                request.as_bytes().len(),
                return_buffer.as_mut_ptr(),
                RETURN_BUFFER_SIZE,
            )
        };

        if res < 0 {
            return Err(res.into());
        }

        return_buffer.truncate(res as usize);
        // This should be safe because unless the Plaid runtime is expressly trying
        // to mess with us, this came from a String in the API module.
        let this_page = String::from_utf8(return_buffer).unwrap();
        let page_invitations = serde_json::from_str::<Vec<RepositoryInvitation>>(&this_page)
            .map_err(|_| PlaidFunctionError::InternalApiError)?;
        if page_invitations.is_empty() {
            break;
        }
        invitations.extend(page_invitations);
    }

    Ok(invitations)
}

/// Parameters sent to the runtime when updating a repository invitation.
#[derive(Deserialize, Serialize)]
pub struct UpdateRepoInvitationParams {
    /// The account owner of the repository. The name is not case sensitive.
    pub owner: String,
    /// The name of the repository without the .git extension. The name is not case sensitive.
    pub repo: String,
    /// The unique identifier of the invitation to update.
    pub invitation_id: u64,
    /// The permissions to grant to the invitee.
    pub permissions: RepositoryInvitationPermission,
}

/// Update the permissions of a pending repository invitation.
///
/// See https://docs.github.com/en/rest/collaborators/invitations?apiVersion=2026-03-10#update-a-repository-invitation
///
/// ## Arguments
/// * `client_id` - Selects which configured GitHub client to use (supports multiple clients).
/// * `owner` - The account owner of the repository. The name is not case sensitive.
/// * `repo` - The name of the repository without the .git extension. The name is not case sensitive.
/// * `invitation_id` - The unique identifier of the invitation to update.
/// * `permissions` - The permissions to grant to the invitee.
///
/// ## Returns
/// * `Ok(RepositoryInvitation)` with the updated invitation, or
/// * `Err(PlaidFunctionError)` if the request fails.
pub fn update_repo_invitation(
    client_id: impl Display,
    owner: impl Display,
    repo: impl Display,
    invitation_id: u64,
    permissions: RepositoryInvitationPermission,
) -> Result<RepositoryInvitation, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(github, update_repo_invitation);
    }

    let params = UpdateRepoInvitationParams {
        owner: owner.to_string(),
        repo: repo.to_string(),
        invitation_id,
        permissions,
    };

    let wrapper = GithubApiWrapper {
        client_id: client_id.to_string(),
        params,
    };

    let request = serde_json::to_string(&wrapper).unwrap(); // safe unwrap

    // Invitation responses include repository metadata; match the listing API's buffer.
    const RETURN_BUFFER_SIZE: usize = 1024 * 1024; // 1 MiB
    let mut return_buffer = vec![0; RETURN_BUFFER_SIZE];

    let res = unsafe {
        github_update_repo_invitation(
            request.as_bytes().as_ptr(),
            request.as_bytes().len(),
            return_buffer.as_mut_ptr(),
            RETURN_BUFFER_SIZE,
        )
    };

    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);
    // This should be safe because unless the Plaid runtime is expressly trying
    // to mess with us, this came from a String in the API module.
    let response = String::from_utf8(return_buffer).unwrap();
    serde_json::from_str::<RepositoryInvitation>(&response)
        .map_err(|_| PlaidFunctionError::InternalApiError)
}

/// Parameters sent to the runtime when deleting a repository invitation.
#[derive(Deserialize, Serialize)]
pub struct DeleteRepoInvitationParams {
    /// The account owner of the repository. The name is not case sensitive.
    pub owner: String,
    /// The name of the repository without the .git extension. The name is not case sensitive.
    pub repo: String,
    /// The unique identifier of the invitation to delete.
    pub invitation_id: u64,
}

/// Delete a pending repository invitation.
///
/// A `false` result means GitHub did not find the invitation: it may already have been
/// accepted, declined or deleted, or the repository may not be visible to the configured
/// GitHub client. In the latter case the invitation can still be pending.
///
/// See https://docs.github.com/en/rest/collaborators/invitations?apiVersion=2026-03-10#delete-a-repository-invitation
///
/// ## Arguments
/// * `client_id` - Selects which configured GitHub client to use (supports multiple clients).
/// * `owner` - The account owner of the repository. The name is not case sensitive.
/// * `repo` - The name of the repository without the .git extension. The name is not case sensitive.
/// * `invitation_id` - The unique identifier of the invitation to delete.
///
/// ## Returns
/// * `Ok(true)` if the invitation was deleted, `Ok(false)` if it was not found, or
/// * `Err(PlaidFunctionError)` if the request fails.
pub fn delete_repo_invitation(
    client_id: impl Display,
    owner: impl Display,
    repo: impl Display,
    invitation_id: u64,
) -> Result<bool, PlaidFunctionError> {
    extern "C" {
        new_host_function!(github, delete_repo_invitation);
    }

    let params = DeleteRepoInvitationParams {
        owner: owner.to_string(),
        repo: repo.to_string(),
        invitation_id,
    };

    let wrapper = GithubApiWrapper {
        client_id: client_id.to_string(),
        params,
    };

    let request = serde_json::to_string(&wrapper).unwrap(); // safe unwrap
    let res = unsafe {
        github_delete_repo_invitation(request.as_bytes().as_ptr(), request.as_bytes().len())
    };

    if res < 0 {
        return Err(res.into());
    }

    Ok(res != 0)
}

#[derive(Deserialize, Serialize)]
pub struct GetCustomPropertiesValuesParams {
    pub owner: String,
    pub repo: String,
}

/// Get custom properties for a repository
/// ## Arguments
///
/// * `client_id` - Selects which configured GitHub client to use (supports multiple clients).
/// * `owner` - The account owner of the repository. The name is not case sensitive.
/// * `repo` - The name of the repository without the .git extension. The name is not case sensitive.
pub fn get_custom_properties_values(
    client_id: impl Display,
    owner: impl Display,
    repo: impl Display,
) -> Result<Vec<RepositoryCustomProperty>, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(github, get_custom_properties_values);
    }

    let params = GetCustomPropertiesValuesParams {
        owner: owner.to_string(),
        repo: repo.to_string(),
    };
    let wrapper = GithubApiWrapper {
        client_id: client_id.to_string(),
        params,
    };
    let request = serde_json::to_string(&wrapper).unwrap();

    const RETURN_BUFFER_SIZE: usize = 1024 * 1024; // 1 MiB
    let mut return_buffer = vec![0; RETURN_BUFFER_SIZE];

    let res = unsafe {
        github_get_custom_properties_values(
            request.as_bytes().as_ptr(),
            request.as_bytes().len(),
            return_buffer.as_mut_ptr(),
            RETURN_BUFFER_SIZE,
        )
    };

    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);
    // This should be safe because unless the Plaid runtime is expressly trying
    // to mess with us, this came from a String in the API module.
    let response_body =
        String::from_utf8(return_buffer).map_err(|_| PlaidFunctionError::InternalApiError)?;
    let response_body = serde_json::from_str::<Vec<RepositoryCustomProperty>>(&response_body)
        .map_err(|_| PlaidFunctionError::InternalApiError)?;

    Ok(response_body)
}

#[derive(Deserialize, Serialize)]
pub struct GetRepoSbomParams {
    pub owner: String,
    pub repo: String,
}

/// Get the software bill of materials (SBOM) for a repository in SPDX JSON format.
/// ## Arguments
/// * `client_id` - Selects which configured GitHub client to use (supports multiple clients).
/// * `owner` - The account owner of the repository.
/// * `repo` - The name of the repository.
pub fn get_repo_sbom(
    client_id: impl Display,
    owner: impl Display,
    repo: impl Display,
) -> Result<SbomResponse, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(github, get_repo_sbom);
    }

    let params = GetRepoSbomParams {
        owner: owner.to_string(),
        repo: repo.to_string(),
    };

    let wrapper = GithubApiWrapper {
        client_id: client_id.to_string(),
        params,
    };
    let request = serde_json::to_string(&wrapper).unwrap();

    const RETURN_BUFFER_SIZE: usize = 5 * 1024 * 1024; // 5 MiB
    let mut return_buffer = vec![0; RETURN_BUFFER_SIZE];

    let res = unsafe {
        github_get_repo_sbom(
            request.as_bytes().as_ptr(),
            request.as_bytes().len(),
            return_buffer.as_mut_ptr(),
            RETURN_BUFFER_SIZE,
        )
    };

    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);
    // This should be safe because unless the Plaid runtime is expressly trying
    // to mess with us, this came from a String in the API module.
    let response = String::from_utf8(return_buffer).unwrap();
    Ok(serde_json::from_str(&response).map_err(|_| PlaidFunctionError::ErrorCouldNotSerialize)?)
}

/// Gets the contents of a file or directory in a repository.
/// ## Arguments
///
/// * `client_id` - Selects which configured GitHub client to use (supports multiple clients).
/// * `organization` - The account owner of the repository. The name is not case sensitive.
/// * `repository_name` - The name of the repository without the .git extension. The name is not case sensitive.
/// * `file_path` - Path of the file or directory to read.
/// * `reference` - The name of the commit/branch/tag.
pub fn fetch_file(
    client_id: impl Display,
    organization: &str,
    repository_name: &str,
    file_path: &str,
    reference: Option<&str>,
) -> Result<String, PlaidFunctionError> {
    fetch_file_with_custom_media_type(
        client_id,
        organization,
        repository_name,
        file_path,
        reference,
        FetchFileCustomMediaType::Default,
    )
}

/// Gets the contents of a file or directory in a repository.
/// ## Arguments
///
/// * `client_id` - Selects which configured GitHub client to use (supports multiple clients).
/// * `organization` - The account owner of the repository. The name is not case sensitive.
/// * `repository_name` - The name of the repository without the .git extension. The name is not case sensitive.
/// * `file_path` - Path of the file or directory to read.
/// * `reference` - The name of the commit/branch/tag.
/// * `media_type` - The media type to fetch.
pub fn fetch_file_with_custom_media_type(
    client_id: impl Display,
    organization: &str,
    repository_name: &str,
    file_path: &str,
    reference: Option<&str>,
    media_type: FetchFileCustomMediaType,
) -> Result<String, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(github, fetch_file_with_custom_media_type);
    }
    const RETURN_BUFFER_SIZE: usize = 5 * 1024 * 1024; // 5 MiB

    let request = FetchFileRequest {
        organization: organization.to_string(),
        repository_name: repository_name.to_string(),
        file_path: file_path.to_string(),
        reference: reference.map(|r| r.to_string()),
        media_type,
    };
    let wrapper = GithubApiWrapper {
        client_id: client_id.to_string(),
        params: request,
    };
    let request = serde_json::to_string(&wrapper).unwrap();

    let mut return_buffer = vec![0; RETURN_BUFFER_SIZE];

    let res = unsafe {
        github_fetch_file_with_custom_media_type(
            request.as_bytes().as_ptr(),
            request.as_bytes().len(),
            return_buffer.as_mut_ptr(),
            RETURN_BUFFER_SIZE,
        )
    };

    // There was an error with the Plaid system. Maybe the API is not
    // configured.
    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);
    // This should be safe because unless the Plaid runtime is expressly trying
    // to mess with us, this came from a String in the API module.
    Ok(String::from_utf8(return_buffer).unwrap())
}

#[derive(Serialize, Deserialize)]
pub struct FetchCommitParams {
    pub user: String,
    pub repo: String,
    pub commit: String,
}

/// Returns the contents of a single commit reference
/// ## Arguments
///
/// * `client_id` - Selects which configured GitHub client to use (supports multiple clients).
/// * `user` - The account owner of the repository. The name is not case sensitive.
/// * `repo` - The name of the repository without the .git extension. The name is not case sensitive.
/// * `commit` - The commit reference. Can be a commit SHA, branch name (heads/BRANCH_NAME), or tag name (tags/TAG_NAME)
pub fn fetch_commit(
    client_id: impl Display,
    user: &str,
    repo: &str,
    commit: &str,
) -> Result<String, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(github, fetch_commit);
    }
    const RETURN_BUFFER_SIZE: usize = 5 * 1024 * 1024; // 5 MiB

    let params = FetchCommitParams {
        user: user.to_string(),
        repo: repo.to_string(),
        commit: commit.to_string(),
    };
    let wrapper = GithubApiWrapper {
        client_id: client_id.to_string(),
        params,
    };
    let request = serde_json::to_string(&wrapper).unwrap();

    let mut return_buffer = vec![0; RETURN_BUFFER_SIZE];

    let res = unsafe {
        github_fetch_commit(
            request.as_bytes().as_ptr(),
            request.as_bytes().len(),
            return_buffer.as_mut_ptr(),
            RETURN_BUFFER_SIZE,
        )
    };

    // There was an error with the Plaid system. Maybe the API is not
    // configured.
    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);
    // This should be safe because unless the Plaid runtime is expressly trying
    // to mess with us, this came from a String in the API module.
    Ok(String::from_utf8(return_buffer).unwrap())
}

/// Creates a new file in a repository (create-only).
///
/// Creates a **new** file in the given `owner` and `repo` at the specified `path`.
/// The `message` will be used as the commit message. The `content` must be
/// provided as raw bytes (e.g., a UTF-8 string’s `.into()` or a `Vec<u8>`).
/// **Do not base64-encode the content** — this function will base64-encode it
/// automatically before sending it to the GitHub API.  
/// If `branch` is omitted, the repository’s default branch is used.
///
/// See the [GitHub API docs](https://docs.github.com/en/rest/repos/contents?apiVersion=2022-11-28#create-or-update-file-contents)
/// for protocol details (this function only supports creation; use the separate
/// update API to modify existing files).
///
/// ## Arguments
/// * `client_id` - Selects which configured GitHub client to use (supports multiple clients).
/// * `owner` - The account or organization that owns the repository.
/// * `repo` - The name of the repository.
/// * `path` - The path, including filename, where the file will be created.
/// * `message` - The commit message to associate with the new file.
/// * `content` - The raw file contents (not base64-encoded).
/// * `branch` - The branch where the file will be created. Defaults to the
///   repository’s default branch if not provided.
///
/// ## Returns
/// * `Ok(String)` with the hash of the created file if the request was successful, or
/// * `Err(PlaidFunctionError)` if the request fails (e.g., file already exists,
///   branch protection, missing configuration).
pub fn create_file(
    client_id: impl Display,
    owner: impl Display,
    repo: impl Display,
    path: impl Display,
    message: impl Display,
    content: impl Into<Vec<u8>>,
    branch: Option<impl Display>,
) -> Result<String, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(github, create_file);
    }

    let request = CreateOrUpdateFileRequest {
        owner: owner.to_string(),
        repo: repo.to_string(),
        path: path.to_string(),
        message: message.to_string(),
        content: content.into(),
        branch: branch.map(|b| b.to_string()),
        sha: None,
    };

    let wrapper = GithubApiWrapper {
        client_id: client_id.to_string(),
        params: request,
    };

    let request = serde_json::to_string(&wrapper).unwrap();
    const RETURN_BUFFER_SIZE: usize = 1024; // 1 KiB
    let mut return_buffer = vec![0; RETURN_BUFFER_SIZE];

    let res = unsafe {
        github_create_file(
            request.as_bytes().as_ptr(),
            request.as_bytes().len(),
            return_buffer.as_mut_ptr(),
            RETURN_BUFFER_SIZE,
        )
    };

    // There was an error with the Plaid system. Maybe the API is not
    // configured.
    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);

    // This should be safe because unless the Plaid runtime is expressly trying
    // to mess with us, this came from a String in the API module.
    let response_body =
        String::from_utf8(return_buffer).map_err(|_| PlaidFunctionError::InternalApiError)?;

    Ok(response_body)
}

/// Updates an existing file in a repository (update-only).
/// Updates an **existing** file in the given `owner` and `repo` at the specified `path`.
/// The `message` will be used as the commit message. The `content` must be provided as raw bytes
/// (e.g., a UTF-8 string’s `.into()` or a `Vec<u8>`).
///
/// **Do not base64-encode the content** — this function will base64-encode it automatically before sending it to the GitHub API.  
/// If `branch` is omitted, the repository’s default branch is used.
/// See the [GitHub API docs](https://docs.github.com/en/rest/repos/contents?apiVersion=2022-11-28#create-or-update-file-contents)
/// for protocol details (this function only supports updates; use the separate create API to create new files).
pub fn update_file(
    client_id: impl Display,
    owner: impl Display,
    repo: impl Display,
    path: impl Display,
    message: impl Display,
    content: impl Into<Vec<u8>>,
    branch: Option<impl Display>,
) -> Result<String, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(github, create_file);
    }

    // Get the SHA of the existing file to update it
    let file = fetch_file(
        &client_id,
        &owner.to_string(),
        &repo.to_string(),
        &path.to_string(),
        branch.as_ref().map(|b| b.to_string()).as_deref(),
    )?;

    let sha = serde_json::from_str::<serde_json::Value>(&file)
        .map_err(|_| PlaidFunctionError::InternalApiError)?
        .as_object()
        .and_then(|obj| obj.get("sha"))
        .and_then(|sha| sha.as_str())
        .ok_or(PlaidFunctionError::InternalApiError)?
        .to_string();

    let request = CreateOrUpdateFileRequest {
        owner: owner.to_string(),
        repo: repo.to_string(),
        path: path.to_string(),
        message: message.to_string(),
        content: content.into(),
        branch: branch.map(|b| b.to_string()),
        sha: Some(sha),
    };

    let wrapper = GithubApiWrapper {
        client_id: client_id.to_string(),
        params: request,
    };

    let request = serde_json::to_string(&wrapper).unwrap();
    const RETURN_BUFFER_SIZE: usize = 1024; // 1 KiB
    let mut return_buffer = vec![0; RETURN_BUFFER_SIZE];

    let res = unsafe {
        github_create_file(
            request.as_bytes().as_ptr(),
            request.as_bytes().len(),
            return_buffer.as_mut_ptr(),
            RETURN_BUFFER_SIZE,
        )
    };

    // There was an error with the Plaid system. Maybe the API is not
    // configured.
    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);

    // This should be safe because unless the Plaid runtime is expressly trying
    // to mess with us, this came from a String in the API module.
    let response_body =
        String::from_utf8(return_buffer).map_err(|_| PlaidFunctionError::InternalApiError)?;

    Ok(response_body)
}

#[derive(Deserialize, Serialize)]
pub struct GetRepoIdFromRepoNameParams {
    pub owner: String,
    pub repo: String,
}

/// Get a repo ID from its name
/// ## Arguments
/// * `client_id` - Selects which configured GitHub client to use (supports multiple clients).
/// * `owner` - The owner of the repo.
/// * `repo` - The name of the repo without the owner.
pub fn get_repo_id_from_repo_name(
    client_id: impl Display,
    owner: impl Display,
    repo: impl Display,
) -> Result<i64, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(github, get_repo_id_from_repo_name);
    }

    const RETURN_BUFFER_SIZE: usize = 32;
    let mut return_buffer = vec![0; RETURN_BUFFER_SIZE];

    let params = GetRepoIdFromRepoNameParams {
        owner: owner.to_string(),
        repo: repo.to_string(),
    };

    let wrapper = GithubApiWrapper {
        client_id: client_id.to_string(),
        params,
    };

    let params = serde_json::to_string(&wrapper).unwrap();

    let res = unsafe {
        github_get_repo_id_from_repo_name(
            params.as_bytes().as_ptr(),
            params.as_bytes().len(),
            return_buffer.as_mut_ptr(),
            RETURN_BUFFER_SIZE,
        )
    };

    // There was an error with the Plaid system. Maybe the API is not
    // configured.
    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);
    // This should be safe because unless the Plaid runtime is expressly trying
    // to mess with us, this came from a String in the API module.
    let response = String::from_utf8(return_buffer).unwrap();
    let response: i64 = response.parse().unwrap();
    Ok(response)
}

#[derive(Deserialize, Serialize)]
pub struct GetRepoNameFromRepoIdParams {
    pub repo_id: String,
}

/// Get a repo_name from a repo ID
/// ## Arguments
/// * `client_id` - Selects which configured GitHub client to use (supports multiple clients).
/// * `repo_id` - The GitHub repo ID.
pub fn get_repo_name_from_repo_id(
    client_id: impl Display,
    repo_id: impl Display,
) -> Result<String, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(github, get_repo_name_from_repo_id);
    }

    const RETURN_BUFFER_SIZE: usize = 64 * 1024; // 64 KiB
    let mut return_buffer = vec![0; RETURN_BUFFER_SIZE];

    let params = GetRepoNameFromRepoIdParams {
        repo_id: repo_id.to_string(),
    };

    let wrapper = GithubApiWrapper {
        client_id: client_id.to_string(),
        params,
    };

    let params = serde_json::to_string(&wrapper).unwrap();

    let res = unsafe {
        github_get_repo_name_from_repo_id(
            params.as_bytes().as_ptr(),
            params.as_bytes().len(),
            return_buffer.as_mut_ptr(),
            RETURN_BUFFER_SIZE,
        )
    };

    // There was an error with the Plaid system. Maybe the API is not
    // configured.
    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);
    // This should be safe because unless the Plaid runtime is expressly trying
    // to mess with us, this came from a String in the API module.
    Ok(String::from_utf8(return_buffer).unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A trimmed-down but structurally faithful repository invitation, as returned by
    /// GET /repos/{owner}/{repo}/invitations
    const REPOSITORY_INVITATION: &str = r#"{
        "id": 1,
        "node_id": "MDEwOlJlcG9zaXRvcnkxMjk2MjY5",
        "repository": { "id": 1296269, "name": "Hello-World", "full_name": "octocat/Hello-World" },
        "invitee": { "login": "octocat", "id": 1, "type": "User", "site_admin": false },
        "inviter": { "login": "octocat", "id": 1, "type": "User", "site_admin": false },
        "permissions": "write",
        "created_at": "2016-06-13T14:52:50-05:00",
        "expired": false,
        "url": "https://api.github.com/user/repository_invitations/1296269",
        "html_url": "https://github.com/octocat/Hello-World/invitations"
    }"#;

    /// A trimmed-down but structurally faithful collaborator permission, as returned by
    /// GET /repos/{owner}/{repo}/collaborators/{username}/permission
    const COLLABORATOR_PERMISSION: &str = r#"{
        "permission": "admin",
        "role_name": "admin",
        "user": {
            "login": "octocat",
            "id": 1,
            "type": "User",
            "site_admin": false,
            "permissions": { "pull": true, "push": true, "admin": true },
            "role_name": "admin"
        }
    }"#;

    #[test]
    fn deserializes_repository_invitation() {
        let invitation: RepositoryInvitation = serde_json::from_str(REPOSITORY_INVITATION).unwrap();
        assert_eq!(invitation.id, 1);
        let invitee = invitation.invitee.as_ref().unwrap();
        assert_eq!(invitee.login, "octocat");
        assert_eq!(invitee.id, 1);
        assert_eq!(invitation.permissions, "write");
        assert_eq!(invitation.expired, Some(false));
        assert_eq!(invitation.created_at, "2016-06-13T14:52:50-05:00");
    }

    #[test]
    fn deserializes_repository_invitation_without_invitee() {
        // Invitations sent to an email address with no GitHub account have a null invitee.
        let json = REPOSITORY_INVITATION.replace(
            r#""invitee": { "login": "octocat", "id": 1, "type": "User", "site_admin": false },"#,
            r#""invitee": null,"#,
        );
        let invitation: RepositoryInvitation = serde_json::from_str(&json).unwrap();
        assert!(invitation.invitee.is_none());
    }

    #[test]
    fn deserializes_repository_invitation_without_expired() {
        // GitHub does not mark `expired` as required, so it may be omitted.
        let json = REPOSITORY_INVITATION.replace(r#""expired": false,"#, "");
        let invitation: RepositoryInvitation = serde_json::from_str(&json).unwrap();
        assert!(invitation.expired.is_none());
    }

    #[test]
    fn deserializes_repository_invitation_list() {
        // The runtime returns a bare JSON array of invitations.
        let json = format!(r#"[{REPOSITORY_INVITATION}]"#);
        let invitations: Vec<RepositoryInvitation> = serde_json::from_str(&json).unwrap();
        assert_eq!(invitations.len(), 1);
        assert_eq!(invitations[0].id, 1);
    }

    #[test]
    fn invitation_permission_uses_github_wire_values() {
        let params = UpdateRepoInvitationParams {
            owner: "octocat".to_string(),
            repo: "Hello-World".to_string(),
            invitation_id: 1,
            permissions: RepositoryInvitationPermission::Maintain,
        };
        let json = serde_json::to_string(&params).unwrap();
        assert!(json.contains(r#""permissions":"maintain""#));

        // Anything GitHub does not accept is rejected when the runtime parses the params.
        let invalid = json.replace("maintain", "owner");
        assert!(serde_json::from_str::<UpdateRepoInvitationParams>(&invalid).is_err());
    }

    #[test]
    fn deserializes_collaborator_permission() {
        let permission: RepositoryCollaboratorPermission =
            serde_json::from_str(COLLABORATOR_PERMISSION).unwrap();
        assert_eq!(permission.permission, "admin");
        assert_eq!(permission.role_name, "admin");
        assert_eq!(permission.user.as_ref().unwrap().login, "octocat");
    }

    #[test]
    fn deserializes_collaborator_permission_without_user() {
        // GitHub marks `user` as nullable.
        let json = r#"{ "permission": "none", "role_name": "none", "user": null }"#;
        let permission: RepositoryCollaboratorPermission = serde_json::from_str(json).unwrap();
        assert_eq!(permission.permission, "none");
        assert!(permission.user.is_none());
    }
}
